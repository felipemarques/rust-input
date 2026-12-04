use super::*;

impl Service {
    /// asks GitHub for the latest version, unless it is asking already
    pub(super) fn check_updates(&mut self) {
        // the next question in any case, also when this one never ends
        self.update_due
            .as_mut()
            .reset(tokio::time::Instant::now() + UPDATE_PERIOD);
        if self.updates.checking {
            return;
        }
        self.updates.checking = true;
        self.notify_frontend(FrontendEvent::Updates(self.updates.clone()));
        let results = self.update_results_tx.clone();
        tokio::task::spawn_local(async move {
            let _ = results.send(update::latest().await);
        });
    }

    /// downloads the new version, checks it and installs it in place of this
    /// one, once asked to (0.51.0)
    pub(super) fn install_update(&mut self) {
        let busy = self.updates.install.as_ref().is_some_and(|i| i.busy());
        let Some(version) = self
            .updates
            .latest
            .clone()
            .filter(|_| self.updates.available)
        else {
            return;
        };
        let Some(kind) = crate::self_update::kind().filter(|_| !busy) else {
            return;
        };
        log::info!("installing RustInput {version} ({kind:?})");
        let progress = self.install_progress_tx.clone();
        progress
            .send(rustinput_ipc::Install::Downloading { done: 0, total: 0 })
            .ok();
        tokio::task::spawn_local(async move {
            let report = progress.clone();
            let result = crate::self_update::install(kind, version.clone(), move |state| {
                report.send(state).ok();
            })
            .await;
            let done = match result {
                Ok(()) => {
                    log::info!(
                        "RustInput {version} is installed: it runs when RustInput starts again"
                    );
                    rustinput_ipc::Install::Installed(version)
                }
                Err(e) => {
                    log::warn!("installing RustInput {version} failed: {e}");
                    rustinput_ipc::Install::Failed(e)
                }
            };
            progress.send(done).ok();
        });
    }

    pub(super) fn updates_checked(&mut self, result: Result<String, String>) {
        self.updates.checking = false;
        match result {
            Ok(latest) => {
                let current = env!("CARGO_PKG_VERSION");
                self.updates.available = update::newer(&latest, current);
                if self.updates.available {
                    log::info!("RustInput {latest} is out, this is {current}");
                } else {
                    log::debug!("RustInput {current} is the latest version");
                }
                self.updates.latest = Some(latest);
                self.updates.error = None;
            }
            Err(e) => {
                log::warn!("could not ask GitHub for the latest version: {e}");
                self.updates.error = Some(e);
                self.update_due
                    .as_mut()
                    .reset(tokio::time::Instant::now() + UPDATE_RETRY);
            }
        }
        self.notify_frontend(FrontendEvent::Updates(self.updates.clone()));
    }
}
