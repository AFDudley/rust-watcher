#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherBootState {
    Uninitialized,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_state_eq() {
        assert_eq!(WatcherBootState::Uninitialized, WatcherBootState::Uninitialized);
    }
}
