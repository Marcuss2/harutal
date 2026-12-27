//! Shared XDG desktop portal helpers for the GUI's native dialogs.
//!
//! `rfd`'s blocking file/folder dialogs drive `ashpd` portal requests through `zbus`, which is
//! built here with its Tokio backend and spawns tasks on the Tokio runtime. Called straight from
//! the egui thread (which has no runtime context) `tokio::task::spawn` panics with
//! "there is no reactor running, must be called from the context of a Tokio 1.x runtime", so
//! every portal dialog runs with the app runtime entered.

/// Runs `dialog` with `runtime` entered as the current Tokio runtime.
pub(crate) fn with_portal_runtime<T>(
    runtime: &tokio::runtime::Handle,
    dialog: impl FnOnce() -> T,
) -> T {
    let _guard = runtime.enter();
    dialog()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_dialogs_run_inside_the_tokio_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "the test thread starts outside any runtime"
        );
        let inside = with_portal_runtime(runtime.handle(), || {
            tokio::runtime::Handle::try_current().is_ok()
        });
        assert!(
            inside,
            "zbus spawns portal tasks on the runtime, so the handle must be entered"
        );
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "the runtime guard is released when the dialog returns"
        );
    }
}
