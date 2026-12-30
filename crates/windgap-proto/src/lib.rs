//! The config contract between the controller and its proxies, and its
//! conversion to and from the [`windgap_core`] model.

mod convert;

pub use convert::{ConvertError, Update};

/// Generated from `proto/windgap/config/v1alpha1/config.proto`.
pub mod v1alpha1 {
    tonic::include_proto!("windgap.config.v1alpha1");
}
