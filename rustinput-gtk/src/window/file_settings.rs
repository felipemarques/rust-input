//! The settings of the file transfers in the preferences.

use super::*;

impl Window {
    pub(crate) fn setup_file_settings(&self, open_transfers: impl Fn() + 'static) {
        let switch_row = |title: &str, subtitle: &str| {
            let row = adw::ActionRow::builder()
                .title(title)
                .subtitle(subtitle)
                .build();
            let switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
            row.add_suffix(&switch);
            row.set_activatable_widget(Some(&switch));
            (row, switch)
        };
        let (send_row, send) = switch_row(
            tr("Send copied files automatically"),
            tr(
                "Files copied in the file manager go along with the pointer. When this \
                is off, only files chosen with “Copy to RustInput” are sent",
            ),
        );
        let (menu_row, menu) = switch_row(
            tr("“Copy to RustInput” in the file manager"),
            tr("In the menu of files and folders: Explorer, Nemo and Nautilus"),
        );
        let (show_row, show) = switch_row(
            tr("Show the transfers window"),
            tr("With the progress, when files are sent or received"),
        );
        let ask_row = adw::ActionRow::builder()
            .title(tr("Ask before receiving more than"))
            .subtitle(tr(
                "Files copied on another computer that come along with the pointer. 0: never ask",
            ))
            .build();
        let ask = gtk::SpinButton::builder()
            .adjustment(&gtk::Adjustment::new(
                0.0,
                0.0,
                1_048_576.0,
                256.0,
                1024.0,
                0.0,
            ))
            .digits(0)
            .numeric(true)
            .valign(gtk::Align::Center)
            .build();
        let mb = gtk::Label::new(Some("MB"));
        mb.add_css_class("dim-label");
        ask_row.add_suffix(&ask);
        ask_row.add_suffix(&mb);
        ask_row.set_activatable_widget(Some(&ask));
        let open_row = adw::ActionRow::builder()
            .title(tr("File transfers"))
            .subtitle(tr("Progress, history and log"))
            .build();
        let open = gtk::Button::builder()
            .label(tr("Open"))
            .valign(gtk::Align::Center)
            .build();
        open.connect_clicked(move |_| open_transfers());
        open_row.add_suffix(&open);
        open_row.set_activatable_widget(Some(&open));
        let group = &self.imp().files_group;
        for row in [&send_row, &ask_row, &menu_row, &show_row, &open_row] {
            group.add(row);
        }
        ask.connect_value_changed(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.file_switch_changed()
        ));
        self.imp().ask_spin.replace(Some(ask));
        for switch in [&send, &menu, &show] {
            switch.connect_active_notify(clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.file_switch_changed()
            ));
        }
        self.imp().file_switches.replace(Some([send, menu, show]));
    }

    /// shows what happens to copied files, as the service has it
    pub(crate) fn set_file_options(&self, options: FileOptions) {
        let imp = self.imp();
        imp.file_options.set(Some(options));
        imp.files_group.set_visible(options.available);
        if let Some([send, menu, show]) = imp.file_switches.borrow().as_ref() {
            imp.updating_files.set(true);
            send.set_active(options.send_copied);
            menu.set_active(options.file_manager_menu);
            show.set_active(options.show_window);
            if let Some(ask) = imp.ask_spin.borrow().as_ref() {
                ask.set_value(options.ask_above_mb as f64);
            }
            imp.updating_files.set(false);
        }
    }

    /// what happens to copied files, once the service said so (for the tray,
    /// macOS has its own menu bar item)
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn file_options(&self) -> Option<FileOptions> {
        self.imp().file_options.get()
    }

    fn file_switch_changed(&self) {
        let imp = self.imp();
        if imp.updating_files.get() {
            return;
        }
        let Some(options) = imp.file_options.get() else {
            return;
        };
        let Some([send, menu, show]) = imp.file_switches.borrow().clone() else {
            return;
        };
        let ask_above_mb = imp
            .ask_spin
            .borrow()
            .as_ref()
            .map_or(options.ask_above_mb, |a| a.value() as u64);
        self.request(FrontendRequest::SetFileOptions(FileOptions {
            send_copied: send.is_active(),
            file_manager_menu: menu.is_active(),
            show_window: show.is_active(),
            ask_above_mb,
            ..options
        }));
    }
}
