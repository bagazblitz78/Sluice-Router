//! Durable state in SQLite.
//!
//! All writes go through one thread that groups queued jobs into a single
//! transaction, so concurrent budget reservations are serialized (and cannot
//! oversubscribe) while sharing the cost of one fsync.

mod audit;
mod budget;
mod db;
mod identity;
mod records;
mod window;

pub use audit::{AuditEntry, AuditKeys, AuditVerdict};
pub use budget::*;
pub use db::{InstanceLock, Store, StoreError, StoreOptions, backup_file, restore_file};
pub use identity::*;
pub use records::*;
pub use rusqlite;
pub use window::window_bounds;
