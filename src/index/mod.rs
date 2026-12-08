pub mod bitvec;
pub mod fm;
pub mod mmap;
pub mod packed;
pub mod sais;
pub mod wavelet;

pub use bitvec::active_popcount_kernel;
pub use fm::{FmBuildTimings, FmIndex, FmSizeBreakdown, RepeatedBlock, DOC_SEP, SENTINEL};
pub use mmap::MmapRegion;
