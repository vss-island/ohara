//! Per-table CRUD/query helpers for the SQLite storage backend.

pub mod commit;
pub mod embed_cache;
pub mod explain;
pub mod head_symbol_snapshot;
pub mod hunk;
pub(crate) mod hunk_hit;
pub mod hunk_symbol;
pub(crate) mod hunk_vector;
pub mod index_metadata;
pub mod indexed_tip;
pub mod prune;
pub mod repo;
pub mod symbol;
