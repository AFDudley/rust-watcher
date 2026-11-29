import Lake
open Lake DSL

package «rust_watcher» where
  leanOptions := #[⟨`autoImplicit, false⟩]

@[default_target]
lean_lib «RustWatcher» where
  roots := #[`RustWatcher]

lean_exe «conformance» where
  root := `RustWatcher.Conformance
