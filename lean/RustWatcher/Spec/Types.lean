namespace RustWatcher

/-- Stage 0 placeholder state confirming Lean 4.35.0 builds cleanly at genesis. -/
inductive WatcherBootState where
  | uninitialized
  deriving Repr, DecidableEq

end RustWatcher
