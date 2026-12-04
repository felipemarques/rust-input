//! The keyboard shortcuts to move between the computers, in Preferences
//! (0.42.0): a switch, and what the shortcuts are.

use std::cell::Cell;

use adw::prelude::*;
use gtk::{glib, glib::clone, subclass::prelude::ObjectSubclassIsExt};
use rustinput_i18n::tr;
use rustinput_ipc::FrontendRequest;

use super::Window;

/// what the window keeps of the group
pub(crate) struct Shortcuts {
    switch: gtk::Switch,
    /// the switch is being set to what the service has
    updating: Cell<bool>,
}

impl Window {
    /// the group goes before the one of the file transfers
    pub(super) fn setup_shortcuts(&self) {
        let group = adw::PreferencesGroup::builder()
            .title(tr("Keyboard shortcuts"))
            .description(tr(
                "They fire when the keys are let go, only if nothing else was pressed: \
                AltGr + Q still types",
            ))
            .build();
        let row = adw::ActionRow::builder()
            .title(tr("Move between the computers with the keyboard"))
            .build();
        let switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
        row.add_suffix(&switch);
        row.set_activatable_widget(Some(&switch));
        group.add(&row);
        for (keys, what) in [
            (
                "AltGr + ⇧ + 1 … 9",
                tr("To that computer, in the order of the list"),
            ),
            ("AltGr + ⇧ + 0", tr("Back to this computer")),
            (
                "AltGr + ⇧ + C",
                tr("The clipboard to the computer the pointer is on, or here from where it came"),
            ),
            (
                "AltGr + ⇧",
                tr("To the other computer and back, or the next one"),
            ),
            ("AltGr + → / ←", tr("The next / the previous computer")),
            (
                "⇧ ⇧",
                tr("The right Shift twice quickly: the next computer"),
            ),
            (
                "⇧ 3 s",
                tr("The right Shift held for 3 seconds: back to this computer, always"),
            ),
        ] {
            let line = adw::ActionRow::builder().title(what).build();
            let label = gtk::Label::new(Some(keys));
            label.add_css_class("dim-label");
            label.add_css_class("monospace");
            line.add_suffix(&label);
            group.add(&line);
        }
        let files = self.imp().files_group.get();
        if let Some(parent) = files.parent().and_then(|p| p.downcast::<gtk::Box>().ok()) {
            parent.insert_child_after(&group, files.prev_sibling().as_ref());
        }
        switch.connect_active_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |switch| {
                let updating = window
                    .imp()
                    .shortcuts
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.updating.get());
                if !updating {
                    window.request(FrontendRequest::SetHotkeys(switch.is_active()));
                }
            }
        ));
        self.imp().shortcuts.replace(Some(Shortcuts {
            switch,
            updating: Cell::new(false),
        }));
    }

    /// Starting RustInput with the session, before the file transfers in
    /// Preferences (Linux and the BSDs, 0.47.0): the window sets it, the
    /// service has nothing to do with it.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub(super) fn setup_autostart(&self) {
        let group = adw::PreferencesGroup::builder()
            .title(tr("Starting"))
            .build();
        let row = adw::ActionRow::builder()
            .title(tr("Start RustInput with the session"))
            .subtitle(tr(
                "Without its window, in the tray. Off: start it from the menu of applications",
            ))
            .build();
        let switch = gtk::Switch::builder()
            .valign(gtk::Align::Center)
            .active(crate::autostart::is_on())
            .build();
        row.add_suffix(&switch);
        row.set_activatable_widget(Some(&switch));
        group.add(&row);
        self.setup_login_screen(&group, &switch);
        let files = self.imp().files_group.get();
        if let Some(parent) = files.parent().and_then(|p| p.downcast::<gtk::Box>().ok()) {
            parent.insert_child_after(&group, files.prev_sibling().as_ref());
        }
        switch.connect_active_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |switch| {
                let on = switch.is_active();
                if let Err(e) = crate::autostart::set(on) {
                    log::warn!("starting with the session: {e}");
                    window.show_toast(&e.to_string());
                    switch.set_active(crate::autostart::is_on());
                } else {
                    log::info!("RustInput starts with the session: {on}");
                }
            }
        ));
    }

    /// The switch for the login screen, in the group of starting: shown only
    /// when `login-screen status` says `enabled` or `disabled`. `enable` also
    /// turns on starting with the session, so that switch is read again.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn setup_login_screen(&self, group: &adw::PreferencesGroup, autostart: &gtk::Switch) {
        use crate::login_screen::{self, Status};
        use std::rc::Rc;

        let row = adw::ActionRow::builder()
            .title(tr("Also at the login screen"))
            .subtitle(tr(
                "After a restart, the other computers can control this one before \
                anyone logs in. Asks for the administrator password.",
            ))
            .visible(false)
            .build();
        let switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
        row.add_suffix(&switch);
        row.set_activatable_widget(Some(&switch));
        group.add(&row);
        let updating = Rc::new(Cell::new(false));

        // reads the state: shows the row, or hides it
        let refresh = Rc::new(clone!(
            #[weak]
            row,
            #[weak]
            switch,
            #[weak]
            autostart,
            #[strong]
            updating,
            move || {
                glib::spawn_future_local(clone!(
                    #[weak]
                    row,
                    #[weak]
                    switch,
                    #[weak]
                    autostart,
                    #[strong]
                    updating,
                    async move {
                        let status = login_screen::status().await;
                        updating.set(true);
                        switch.set_active(status == Some(Status::Enabled));
                        updating.set(false);
                        row.set_visible(matches!(status, Some(Status::Enabled | Status::Disabled)));
                        autostart.set_active(crate::autostart::is_on());
                    }
                ));
            }
        ));
        refresh();

        switch.connect_active_notify(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            updating,
            #[strong]
            refresh,
            move |switch| {
                if updating.get() {
                    return;
                }
                let on = switch.is_active();
                switch.set_sensitive(false);
                glib::spawn_future_local(clone!(
                    #[weak]
                    switch,
                    #[strong]
                    refresh,
                    async move {
                        if let Err(e) = login_screen::set(on).await {
                            log::warn!("login screen: {e}");
                            window.show_toast(&e);
                        }
                        switch.set_sensitive(true);
                        refresh();
                    }
                ));
            }
        ));
    }

    /// whether the shortcuts are on, as the service has it
    pub(crate) fn set_hotkeys(&self, on: bool) {
        if let Some(s) = self.imp().shortcuts.borrow().as_ref() {
            s.updating.set(true);
            s.switch.set_active(on);
            s.updating.set(false);
        }
    }
}
