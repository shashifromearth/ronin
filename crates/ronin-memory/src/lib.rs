//! Ronin's memory.
//!
//! * Recall: [`HybridMemory`] implements `ronin_core::traits::memory::Memory`. Dense retrieval
//!   (embeddings in a [`VectorStore`](ronin_core::traits::memory::VectorStore)) and BM25
//!   ([`LexicalIndex`]) run in parallel; their rankings are fused with reciprocal rank fusion and
//!   metadata filters apply to both. Backends: [`QdrantMemory`] (dense + sparse BM25 vectors in one
//!   collection) or the in-process [`InMemoryVectorStore`] + [`InMemoryLexical`].
//! * Records: [`MongoNoSql`] implements every `ronin_core` store trait (tasks, runs, steps,
//!   checkpoints, artifacts, drafts, the audit chain).

pub mod chunk;
pub mod hybrid;
pub mod lexical;
pub mod local;
pub mod rrf;
pub mod text;
pub mod vector;

#[cfg(feature = "mongo")]
pub mod mongo;
#[cfg(feature = "qdrant")]
pub mod qdrant;

pub use chunk::{ChunkConfig, chunk_record};
pub use hybrid::{HybridConfig, HybridMemory};
pub use lexical::{InMemoryLexical, LexicalIndex};
pub use local::{FileIndex, FileStore};
#[cfg(feature = "mongo")]
pub use mongo::{MongoConfig, MongoNoSql};
#[cfg(feature = "qdrant")]
pub use qdrant::{QdrantConfig, QdrantMemory};
pub use text::Bm25Params;
pub use vector::InMemoryVectorStore;
