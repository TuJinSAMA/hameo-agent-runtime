//! Versioned append-only JSONL persistence backend implementing [`hameo_session::SessionStore`].

mod jsonl;

pub use jsonl::JsonlFileHeader;
pub use jsonl::JsonlSessionStore;
pub use jsonl::JsonlStoreConfig;
pub use jsonl::JsonlStoreRequest;
pub use jsonl::StorageError;
