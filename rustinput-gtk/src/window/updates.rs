//! The row of the preferences and the line under the header bar about new
//! versions, and the install.

use super::*;

impl Window {
    /// the row of the preferences and the line under the header bar, from
    /// what the service knows
    pub(super) fn show_updates(&self) {
        let imp = self.imp();
        let state = imp.updates.borrow().clone();
        imp.updating_update_switch.set(true);
        imp.update_check_switch
            .set_active(state.check == Some(true));
        imp.updating_update_switch.set(false);

        let current = crate::APP_VERSION.get().copied().unwrap_or_default();
        let latest = state.latest.clone().unwrap_or_default();
        let installing = state.install.as_ref().is_some_and(|i| i.busy());
        let installed = matches!(state.install, Some(Install::Installed(_)));
        let status = if let Some(install) = &state.install {
            install_status(install, &latest)
        } else if state.checking {
            tr("Asking GitHub…").to_owned()
        } else if let Some(error) = &state.error {
            trf("Could not ask GitHub: {error}", &[("error", error)])
        } else if state.available {
            trf(
                "RustInput {version} is out; this computer has {current}",
                &[("version", &latest), ("current", &current)],
            )
        } else if state.latest.is_some() {
            trf("{version} is the latest version", &[("version", &current)])
        } else {
            trf("This computer has {current}", &[("current", &current)])
        };
        imp.update_status_row.set_subtitle(&crate::plain(&status));
        imp.update_check_button.set_sensitive(!state.checking);
        imp.update_install_button.set_visible(state.available);
        imp.update_install_button.set_sensitive(!installing);
        imp.update_install_button.set_label(if installed {
            tr("Restart now")
        } else {
            install_label(state.installable)
        });

        let dismissed = imp.update_dismissed.borrow().clone();
        let banner = match state.check {
            None => Some((
                tr(
                    "Should RustInput look for new versions? It asks GitHub for the number of \
                    the latest version when it starts and every 12 hours; nothing about you \
                    or your computers is sent.",
                )
                .to_owned(),
                tr("No"),
                tr("Yes, look for them"),
            )),
            Some(true) if installed || installing => Some((status.clone(), tr("Later"), {
                if installed {
                    tr("Restart now")
                } else {
                    install_label(state.installable)
                }
            })),
            Some(true) if state.available && dismissed.as_deref() != state.latest.as_deref() => {
                Some((
                    trf(
                        "RustInput {version} is out; this computer has {current}.",
                        &[("version", &latest), ("current", &current)],
                    ),
                    tr("Later"),
                    install_label(state.installable),
                ))
            }
            _ => None,
        };
        match banner {
            Some((text, no, yes)) => {
                imp.update_label.set_text(&text);
                imp.update_no.set_label(no);
                imp.update_yes.set_label(yes);
                imp.update_yes.set_sensitive(!installing);
                imp.update_revealer.set_reveal_child(true);
            }
            None => imp.update_revealer.set_reveal_child(false),
        }
    }

    /// the answer in the line under the header bar: to the question whether
    /// to look for new versions, or to the new version
    pub(crate) fn update_answered(&self, yes: bool) {
        let state = self.imp().updates.borrow().clone();
        if state.check.is_none() {
            self.request(FrontendRequest::SetCheckUpdates(yes));
            self.imp().update_revealer.set_reveal_child(false);
        } else if yes {
            self.install_update();
        } else {
            // until the next version
            self.imp().update_dismissed.replace(state.latest);
            self.show_updates();
        }
    }

    /// Gets the new version: on Linux RustInput installs it itself (0.51.0),
    /// and once installed this starts RustInput again; on Windows the updater
    /// the installer put beside RustInput, which asks for administrator
    /// rights, closes RustInput and installs; elsewhere the page of the
    /// release opens.
    pub(crate) fn install_update(&self) {
        let state = self.imp().updates.borrow().clone();
        if matches!(state.install, Some(Install::Installed(_))) {
            let _ = WidgetExt::activate_action(self, "app.restart", None);
            return;
        }
        if state.installable {
            if !state.install.as_ref().is_some_and(|i| i.busy()) {
                self.request(FrontendRequest::InstallUpdate);
            }
            return;
        }
        #[cfg(windows)]
        if let Some(script) = updater_script() {
            let powershell = std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
                .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            match std::process::Command::new(powershell)
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&script)
                .spawn()
            {
                Ok(_) => {
                    self.show_toast(tr(
                        "The update starts: Windows asks for administrator rights",
                    ));
                    return;
                }
                Err(e) => log::warn!("could not start {}: {e}", script.display()),
            }
        }
        let url = self.imp().updates.borrow().url.clone();
        self.open_uri(&url);
    }
}
