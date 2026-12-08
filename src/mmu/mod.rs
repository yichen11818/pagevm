pub mod docx;
pub mod page_table;
pub mod parser;
pub mod store;

pub use page_table::{CrossRef, DocEntry, DocMetadata, PageEntry, PageKind, SegmentMeta};
pub use store::{
    BuildPhaseTimings, ExportReport, HitLocation, IndexOptions, IndexReport, OpenOptions,
    PageSearchHit, QuoteVerification, StoreStats, VmStore,
};
