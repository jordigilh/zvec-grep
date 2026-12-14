//! Apple-GPU embedding backend (issues #74 and #103), opt-in behind the `mlx`
//! feature.
//!
//! Declarative module: [`model`] owns the catalog-backed SPI implementation,
//! [`worker`] the array-owning thread and its cancellation/panic contract,
//! [`forward`] the numerics — one submodule per hosted architecture (`jina`,
//! `bert`) over shared compiled-graph machinery — and [`weights`] the
//! per-architecture safetensors layouts. `Array` is `!Send`, so nothing in
//! `forward`/`weights` crosses a thread.

mod forward;
mod model;
mod weights;
mod worker;

pub(crate) use model::MlxEmbeddingModel;

#[cfg(test)]
mod tests;
