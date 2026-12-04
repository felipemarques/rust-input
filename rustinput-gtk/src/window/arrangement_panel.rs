//! The page of the arrangement: its editor, its state line and the rows of the
//! links of the selected computer.

use super::*;

impl Window {
    /// The page of the arrangement: the editor with a line on what is not
    /// applied or not reached, Undo and Apply below it, and beside it the
    /// selected computer: the computers next to it, each with whether they
    /// meet over the whole edges, and the way to its connection.
    pub(crate) fn setup_arrangement(&self) {
        let area = ArrangementArea::default();
        let frame = gtk::Frame::builder()
            .child(&area)
            .vexpand(true)
            .hexpand(true)
            .build();
        frame.add_css_class("view");
        frame.add_css_class("arrangement");
        let status = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .hexpand(true)
            .build();
        status.add_css_class("dim-label");
        let undo = gtk::Button::with_label(tr("Undo changes"));
        let apply = gtk::Button::with_label(tr("Apply"));
        apply.add_css_class("suggested-action");
        let identify = gtk::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("video-display-symbolic")
                    .label(tr("Identify monitors"))
                    .build(),
            )
            .tooltip_text(tr(
                "Shows the number of each monitor on it for a few seconds, on every computer",
            ))
            .build();
        let bar = gtk::Box::builder().spacing(8).margin_top(10).build();
        bar.append(&identify);
        bar.append(&status);
        bar.append(&undo);
        bar.append(&apply);
        let editor = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .vexpand(true)
            .build();
        editor.append(&frame);
        editor.append(&bar);

        let links_title = gtk::Label::builder().xalign(0.0).wrap(true).build();
        links_title.add_css_class("heading");
        let hint = gtk::Label::builder()
            .label(tr(
                "Click a computer to see where the mouse leaves it and to choose whole edges.",
            ))
            .xalign(0.0)
            .wrap(true)
            .build();
        hint.add_css_class("dim-label");
        let links = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        links.add_css_class("boxed-list");
        let details = gtk::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("go-next-symbolic")
                    .label(tr("Connection settings"))
                    .build(),
            )
            .halign(gtk::Align::Start)
            .margin_top(6)
            .build();
        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .width_request(300)
            .hexpand(false)
            .build();
        panel.append(&links_title);
        panel.append(&hint);
        panel.append(&links);
        panel.append(&details);

        // a column of its own width: the editor takes the rest
        let side = adw::Clamp::builder()
            .maximum_size(340)
            .tightening_threshold(340)
            .hexpand(false)
            .valign(gtk::Align::Start)
            .child(&panel)
            .build();
        let content = gtk::Box::builder().spacing(24).vexpand(true).build();
        content.append(&editor);
        content.append(&side);
        self.imp().arrangement_box.append(&content);

        area.connect_changed(clone!(
            #[weak(rename_to = window)]
            self,
            move || window.arrangement_changed_here()
        ));
        area.connect_selected(clone!(
            #[weak(rename_to = window)]
            self,
            move |handle| {
                if let Some(parts) = window.imp().arrangement.borrow().as_ref() {
                    parts.selected.set(handle);
                }
                window.open_connection(handle);
                window.arrangement_changed_here();
            }
        ));
        undo.connect_clicked(clone!(
            #[weak]
            area,
            move |_| area.undo()
        ));
        identify.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.request(FrontendRequest::IdentifyMonitors)
        ));
        apply.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.apply_arrangement()
        ));
        details.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.show_connection_of_selected()
        ));
        self.imp().arrangement.replace(Some(ArrangementParts {
            area,
            status,
            apply,
            undo,
            links,
            links_title,
            hint,
            details,
            selected: Default::default(),
            shown_links: RefCell::new(None),
        }));
        self.arrangement_changed_here();
    }

    /// the connection of the computer selected in the arrangement, open, on
    /// the page of the computers
    fn show_connection_of_selected(&self) {
        let Some(handle) = self
            .imp()
            .arrangement
            .borrow()
            .as_ref()
            .and_then(|p| p.selected.get())
        else {
            return;
        };
        self.imp().stack.set_visible_child_name("computers");
        self.open_connection(Some(handle));
        if let Some(row) = self.row_for_handle(handle) {
            row.grab_focus();
        }
    }

    /// the service told how the computers are arranged
    pub(crate) fn show_arrangement(&self, view: &rustinput_ipc::layout::ArrangementView) {
        if let Some(parts) = self.imp().arrangement.borrow().as_ref() {
            parts.area.set_view(view);
        }
        let arranged = !view.layout.machines.is_empty();
        for idx in 0..self.clients().n_items() {
            if let Some(row) = self.row_by_idx(idx as i32) {
                row.set_arranged(arranged);
                // the version it runs, once it described itself
                let handle = self.client_by_idx(idx).map(|c| c.get_data().handle);
                let version = view
                    .peers
                    .iter()
                    .find(|p| Some(p.handle) == handle && !p.version.is_empty())
                    .map(|p| p.version.clone());
                row.set_version(version);
            }
        }
    }

    /// the connection of the computer selected in the arrangement opens,
    /// the others close
    fn open_connection(&self, handle: Option<ClientHandle>) {
        for idx in 0..self.clients().n_items() {
            let (Some(client), Some(row)) = (self.client_by_idx(idx), self.row_by_idx(idx as i32))
            else {
                continue;
            };
            let open = Some(client.handle()) == handle;
            if row.is_expanded() != open {
                row.set_expanded(open);
            }
        }
    }

    pub(super) fn select_in_arrangement(&self, handle: ClientHandle) {
        if let Some(parts) = self.imp().arrangement.borrow().as_ref() {
            parts.area.select(handle);
        }
    }

    /// the computer the mouse of this one is on, none for this one
    pub(crate) fn set_pointer_at(&self, handle: Option<ClientHandle>) {
        if let Some(parts) = self.imp().arrangement.borrow().as_ref() {
            parts.area.set_pointer_at(handle);
        }
    }

    fn apply_arrangement(&self) {
        let Some(layout) = self
            .imp()
            .arrangement
            .borrow()
            .as_ref()
            .map(|p| p.area.layout())
        else {
            return;
        };
        self.request(FrontendRequest::Arrange(layout));
        if let Some(parts) = self.imp().arrangement.borrow().as_ref() {
            parts.area.mark_applied();
        }
        self.show_toast(tr("Arrangement applied"));
    }

    /// the computer `name` did not show the numbers of its monitors
    pub(crate) fn monitors_not_identified(&self, name: &str, error: &str) {
        self.show_toast(&trf(
            "{name} did not show the numbers of its monitors: {error}",
            &[("name", &name), ("error", &error)],
        ));
    }

    /// the screen of the computer `name` did not lock
    pub(crate) fn screen_not_locked(&self, name: &str, error: &str) {
        self.show_toast(&trf(
            "The screen of {name} did not lock: {error}",
            &[("name", &name), ("error", &error)],
        ));
    }

    /// the arrangement went to `name`, or not
    pub(crate) fn arrangement_sent(&self, name: &str, error: Option<&str>) {
        match error {
            None => self.show_toast(&trf("Arrangement sent to {name}", &[("name", &name)])),
            Some(e) => self.show_toast(&trf(
                "Arrangement not sent to {name}: {error}",
                &[("name", &name), ("error", &e)],
            )),
        }
    }

    /// another computer changed the arrangement
    pub(crate) fn arrangement_received(&self, by: &str) {
        self.show_toast(&trf("{name} changed the arrangement", &[("name", &by)]));
    }

    /// what the line under the editor says, the buttons and the rows of the
    /// selected computer, after any change in the editor
    fn arrangement_changed_here(&self) {
        let parts = self.imp().arrangement.borrow();
        let Some(parts) = parts.as_ref() else {
            return;
        };
        let dirty = parts.area.is_dirty();
        let unreachable = parts.area.unreachable();
        let guessed = parts.area.guessed();
        let text = if !unreachable.is_empty() {
            trf(
                "{names} does not touch a computer this one reaches: move it next to one",
                &[("names", &unreachable.join(", "))],
            )
        } else if parts.area.is_proposal() && dirty {
            tr("Made from the connections as they are now: arrange and apply").to_owned()
        } else if dirty {
            tr("Changes not applied yet").to_owned()
        } else if !guessed.is_empty() {
            trf(
                "{names} did not tell its size: update RustInput there to 0.26.0 or newer",
                &[("names", &guessed.join(", "))],
            )
        } else {
            tr("Applied on the computers of the arrangement").to_owned()
        };
        parts.status.set_text(&text);
        parts.apply.set_sensitive(dirty && unreachable.is_empty());
        parts.undo.set_sensitive(dirty && !parts.area.is_proposal());

        let selected = parts.area.selected_name();
        let links = parts.area.selected_links();
        parts.links_title.set_visible(selected.is_some());
        parts.links.set_visible(selected.is_some());
        parts.hint.set_visible(selected.is_none());
        parts
            .details
            .set_visible(selected.is_some() && parts.selected.get().is_some());
        let Some(selected) = selected else {
            self.clear_link_rows(parts);
            return;
        };
        parts.links_title.set_text(&trf(
            "Where the mouse leaves {name}",
            &[("name", &selected)],
        ));
        // The rows stay while only the "whole edge" switches changed: the
        // user may be toggling one right now.
        let same_shape = |shown: &ShownLinks| {
            shown.selected == selected
                && shown.links.len() == links.len()
                && shown.links.iter().zip(&links).all(|(a, b)| {
                    a.other == b.other
                        && a.other_name == b.other_name
                        && a.pos == b.pos
                        && a.part == b.part
                        && a.can_be_whole == b.can_be_whole
                })
        };
        if let Some(shown) = parts.shown_links.borrow_mut().as_mut() {
            if same_shape(shown) {
                for ((row, switch, handler), (old, link)) in
                    shown.rows.iter().zip(shown.links.iter_mut().zip(&links))
                {
                    if old.whole != link.whole {
                        row.set_subtitle(&crate::plain(&link_subtitle(link)));
                        let active = link.whole && link.can_be_whole;
                        if switch.is_active() != active {
                            switch.block_signal(handler);
                            switch.set_active(active);
                            switch.unblock_signal(handler);
                        }
                        old.whole = link.whole;
                    }
                }
                return;
            }
        }
        self.clear_link_rows(parts);
        if links.is_empty() {
            let row = adw::ActionRow::builder()
                .title(tr("Nowhere"))
                .subtitle(tr("It touches no other computer"))
                .build();
            parts.links.append(&row);
        }
        let mut rows = Vec::new();
        for link in &links {
            let name = &link.other_name;
            let title = match link.pos {
                Position::Left => trf("Left edge: {name}", &[("name", name)]),
                Position::Right => trf("Right edge: {name}", &[("name", name)]),
                Position::Top => trf("Top edge: {name}", &[("name", name)]),
                Position::Bottom => trf("Bottom edge: {name}", &[("name", name)]),
            };
            let row = adw::ActionRow::builder()
                .title(crate::plain(&title).as_str())
                .subtitle(crate::plain(&link_subtitle(link)).as_str())
                .build();
            let switch = gtk::Switch::builder()
                .valign(gtk::Align::Center)
                .active(link.whole && link.can_be_whole)
                .sensitive(link.can_be_whole)
                .tooltip_text(tr("Whole edge, in proportion"))
                .build();
            let other = link.other.clone();
            let handler = switch.connect_active_notify(clone!(
                #[weak(rename_to = area)]
                parts.area,
                move |switch| area.set_whole(&other, switch.is_active())
            ));
            row.add_suffix(&switch);
            row.set_activatable_widget(Some(&switch));
            parts.links.append(&row);
            rows.push((row, switch, handler));
        }
        parts.shown_links.replace(Some(ShownLinks {
            selected,
            links,
            rows,
        }));
    }

    fn clear_link_rows(&self, parts: &ArrangementParts) {
        parts.shown_links.replace(None);
        while let Some(row) = parts.links.first_child() {
            parts.links.remove(&row);
        }
    }
}
