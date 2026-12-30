//! Routing model for Windgap.
//!
//! This crate knows nothing about Pingora or Kubernetes. The controller
//! produces a [`Snapshot`], the proxy compiles it into a [`RoutingTable`] and
//! asks the table what to do with each request.

mod host;
mod patch;
mod snapshot;
mod table;

pub use host::{HostPattern, normalize_host};
pub use patch::{Patch, PatchError, RoutesPatch};
pub use snapshot::{
    Backend, HeaderMatch, HeaderModifier, Listener, PathMatch, Redirect, Retry, Route, RouteMatch, Snapshot, Timeouts,
    Tls, path_regex,
};
pub use table::{CompiledRoute, Pick, RequestView, RoutingTable};
