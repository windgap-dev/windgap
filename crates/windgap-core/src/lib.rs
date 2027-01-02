//! Routing model for Windgap.
//!
//! This crate knows nothing about Pingora or Kubernetes. The controller
//! produces a [`Snapshot`], the proxy compiles it into a [`RoutingTable`] and
//! asks the table what to do with each request.

mod cors;
mod host;
mod patch;
mod snapshot;
mod table;

pub use cors::{CORS_HEADERS, Cors, CorsPolicy};
pub use host::{HostPattern, normalize_host};
pub use patch::{Patch, PatchError, RoutesPatch};
pub use snapshot::{
    Backend, BackendProtocol, HeaderMatch, HeaderModifier, Listener, Mirror, PathMatch, PathModifier, QueryMatch,
    Redirect, Retry, Rewrite, Route, RouteMatch, Snapshot, Timeouts, Tls, path_regex,
};
pub use table::{CompiledRoute, Found, Pick, RequestView, RoutingTable};
