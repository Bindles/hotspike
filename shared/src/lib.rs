pub mod linker;
pub mod status;

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

/// Host-owned state, shared by host tasks. Keep it out of worker-owned
/// statics: anything the worker owns is dropped or leaked when the library
/// unloads, while this value lives for the whole host process.
#[derive(Clone)]
pub struct AppState {
    pub hits: Arc<AtomicUsize>,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            hits: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}
