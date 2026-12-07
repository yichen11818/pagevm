//! **PageVM** — Virtual Memory for LLMs.
//!
//! A zero-chunk, zero-vector knowledge engine combining:
//! - Compressed FM-Index self-index (`Infini-gram mini`, `arXiv:2506.12229`):
//!   `O(n)` SA-IS suffix array, Burrows-Wheeler Transform, Huffman-shaped Wavelet Tree
//!   with uniform-word elision, bit-packed sampled SA/ISA for lossless byte reconstruction.
//! - Native structural Page Table (MMU) with LSM delta segments & CRC32 `.pvm` format.
//! - OS working-memory RAM pager + MemR³ Evidence-Gap State Machine & Context GC
//!   (`arXiv:2512.20237`) with verbatim FM-Index quote verification.
//! - RLM programmable query runtime & recursive sub-query engine (`arXiv:2512.24601`).
//! - Sleep-time consolidation daemon (`arXiv:2504.13171`): compaction, LCP duplicate
//!   detection, metadata version-override analysis, optional LLM summaries, and Living Wiki export.

pub mod engine;
pub mod error;
pub mod index;
pub mod mmu;
pub mod server;

pub use error::{PageVmError, Result};
pub use index::FmIndex;
pub use mmu::{IndexOptions, StoreStats, VmStore};
