//! A disconnected handle for operating without a local kernel.
pub(crate) fn empty() -> std::sync::Arc<senate_core::Admin> {
    senate_core::Admin::detached()
}
