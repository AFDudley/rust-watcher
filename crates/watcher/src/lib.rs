#![forbid(unsafe_code)]

pub use rust_watcher_core_model::{
    action_label, cursor_of, step, BlockHash, BlockHeader, BlockProgress, CursorState,
    StepResult, WatcherAction, WatcherRequest,
};

#[cfg(test)]
mod tests {
    use super::{step, BlockHash, BlockHeader, CursorState, WatcherAction, WatcherRequest};

    #[test]
    fn exposes_the_core_model_step_function() {
        let header = BlockHeader {
            hash: BlockHash { val: 1 },
            parent_hash: BlockHash { val: 0 },
            number: 0,
            timestamp: 0,
        };
        let result = step(&[], &WatcherRequest::IncomingHeader { header, num_events: 0 });
        assert_eq!(result.action, WatcherAction::Extend);
        assert!(matches!(
            super::cursor_of(&result.chain),
            CursorState::Synced { .. }
        ));
    }
}
