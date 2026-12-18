//! Offline editing and comparison of saved HTTP test cases.
//!
//! Use [`RequestTemplate`] to inspect or edit one local request. Compile an
//! [`AnalysisConfig`] once to inspect recorded responses with [`Analyzer`].
//! Store the derived rows in a [`ResultStore`] for filtering and export.
//! No operation here initiates network traffic.

mod analysis;
mod batch;
mod store;
mod template;

pub use analysis::{AnalysisConfig, Analyzer, ColumnError, Extractor, ResultRow};
pub use batch::{AnalysisBatch, AnalysisControl, AnalysisFailure, AnalysisProgress, AnalysisState};
pub use store::{Column, ResultFilter, ResultStore, ResultView, Sort};
pub use template::{Position, RequestTemplate, TemplateError};

#[cfg(test)]
mod tests;
