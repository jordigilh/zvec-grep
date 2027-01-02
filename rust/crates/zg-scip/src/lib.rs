//! SCIP index ingestion (proto → SQLite) and the scip-java index runner.
//!
//! Design of record: `docs/design/scip-java-indexer-206-20270101.md`.

pub mod error;
pub mod ingest;
pub mod proto;
pub mod runner;
pub mod symbol;

pub use error::ScipError;
