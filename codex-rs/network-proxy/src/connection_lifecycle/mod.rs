mod listeners;
mod scope;
mod service;

pub(crate) use listeners::ProxyListeners;
pub(crate) use service::CancelOnShutdown;

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
