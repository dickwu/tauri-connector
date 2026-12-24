//! Durable application-side workflows. Transport sessions never own logical runs.

pub(crate) mod budget;
mod dom;
pub(crate) mod journal;
mod output;
pub mod resources;
mod security;
mod service;

/// The page module `runtime::manifest` ships for workflows: one expression that
/// gives `page.js` the helpers with which the single commands click and type.
pub(crate) const PAGE_JS: &str = concat!(
    "(() => {\nconst connectorClick = (",
    include_str!("../../js/click.js"),
    ");\nconst connectorInput = (",
    include_str!("../../js/input.js"),
    ");\nreturn (",
    include_str!("page.js"),
    ");\n})()"
);

pub use service::WorkflowService;
pub use service::call;
