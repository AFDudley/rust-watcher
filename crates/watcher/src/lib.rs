#![forbid(unsafe_code)]

pub use rust_watcher_core_model::WatcherBootState;

pub fn boot_state() -> WatcherBootState {
    WatcherBootState::Uninitialized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_boot_state() {
        assert_eq!(boot_state(), WatcherBootState::Uninitialized);
    }
}
