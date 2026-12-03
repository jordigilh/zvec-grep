//! Search over an existing workspace index using FTS and vectors.

pub(crate) mod context;
mod format_filter;
mod path_filter;
mod pipeline;
pub(crate) mod service;
mod shape;
mod sibling;
pub(crate) mod storage;

pub(crate) mod writer;
