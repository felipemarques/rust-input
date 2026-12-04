use super::*;

impl Service {
    /// the computers of the list switched on: handle, name, fingerprint if
    /// known (for the shared sound)
    pub(super) fn sound_clients(&self) -> Vec<(ClientHandle, String, Option<String>)> {
        self.client_manager
            .registered_clients()
            .into_iter()
            .filter(|h| {
                self.client_manager
                    .get_state(*h)
                    .is_some_and(|(_, state)| state.active)
            })
            .map(|h| {
                let (fingerprint, name) = self.peer(h);
                (h, name, fingerprint)
            })
            .collect()
    }

    /// every second while the sound is shared: hands out the streams again,
    /// stops sending to a computer that went quiet, tells the window
    pub(super) fn sound_turn(&mut self) {
        let clients = self.sound_clients();
        for offer in self.sound.offers_due(&clients) {
            let (cert, addrs, keys) = (
                self.cert.clone(),
                self.client_addrs(offer.handle),
                self.authorized_keys.clone(),
            );
            let results = self.sound_results_tx.clone();
            tokio::task::spawn_local(async move {
                let (handle, stream) = (offer.handle, offer.id);
                // only a computer authorized here gets a key
                let expected = match offer.fingerprint {
                    Some(f) => f,
                    None => match arrangement::describe(cert.clone(), addrs.clone(), None).await {
                        Ok((f, _)) => f,
                        Err(e) => {
                            let _ = results.send((handle, None, stream, Err(e.to_string())));
                            return;
                        }
                    },
                };
                if !keys.read().expect("lock").contains_key(&expected) {
                    let why = "it is not authorized here".to_owned();
                    let _ = results.send((handle, Some(expected), stream, Err(why)));
                    return;
                }
                let answer = arrangement::sound(
                    cert,
                    addrs,
                    expected.clone(),
                    offer.port,
                    offer.stream,
                    offer.key,
                    offer.microphone,
                )
                .await
                .map(|_| ())
                .map_err(|e| match e {
                    // its own words
                    arrangement::ArrangeError::Refused(reason) => reason,
                    e => e.to_string(),
                });
                let _ = results.send((handle, Some(expected), stream, answer));
            });
        }
        self.sound.tick();
        self.show_sound();
    }

    pub(super) fn sound_answered(
        &mut self,
        handle: ClientHandle,
        fingerprint: Option<String>,
        stream: crate::sound::wire::StreamId,
        answer: Result<(), String>,
    ) {
        let volume = fingerprint
            .as_deref()
            .map(|f| self.config.sound_volume(f))
            .unwrap_or_default();
        self.sound.answered(
            handle,
            fingerprint,
            stream,
            answer,
            (volume.volume, volume.muted),
        );
        self.show_sound();
    }

    pub(super) fn sound_state(&self) -> rustinput_ipc::SoundState {
        self.sound.state(|fingerprint| {
            let v = self.config.sound_volume(fingerprint);
            (v.volume, v.muted)
        })
    }

    /// tells the window about the sound, when something changed
    pub(super) fn show_sound(&mut self) {
        let state = self.sound_state();
        if self.sound_shown.as_ref() != Some(&state) {
            self.sound_shown = Some(state.clone());
            self.notify_frontend(FrontendEvent::Sound(state));
        }
    }
}
