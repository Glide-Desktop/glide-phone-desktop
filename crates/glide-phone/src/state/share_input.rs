use std::collections::HashSet;
use std::path::PathBuf;
use tokio::sync::mpsc::UnboundedSender;

use super::PhoneManager;
use super::connection::remember;
use crate::edge::{Captured, Edge, EdgeCapture, Translator};

/// The cursor going over to a phone at a screen edge (`shareinputdevices`).
#[derive(Default)]
pub(super) struct ShareInput {
    pub(super) edge: Option<Edge>,
    pub(super) path: Option<PathBuf>,
    /// Set by the daemon; the strip's events arrive here.
    pub(super) events: Option<UnboundedSender<Captured>>,
    pub(super) capture: Option<EdgeCapture>,
    /// The phone that has the cursor now.
    pub(super) target: Option<String>,
    pub(super) translator: Translator,
    /// Phones that accept `shareinputdevices.request` (from their identity).
    pub(super) receivers: HashSet<String>,
}

impl PhoneManager {
    /// Remembers whether a phone takes the cursor at a screen edge (its identity says so).
    pub fn remember_input_receiver(&mut self, device_id: &str, accepts: bool) {
        remember(&mut self.share_input.receivers, device_id, accepts);
        self.refresh_share_input();
    }

    /// The screen edge the phone sits on, when sharing the cursor is on.
    #[must_use]
    pub fn share_input_edge(&self) -> Option<Edge> {
        self.share_input.edge
    }

    /// Turns sharing the cursor on at `edge` (or off) and remembers it.
    /// Returns false (and keeps the old setting) when the strip can't be shown.
    pub fn set_share_input_edge(&mut self, edge: Option<Edge>) -> bool {
        let previous = self.share_input.edge;
        self.share_input.edge = edge;
        self.apply_share_input();
        if self.wants_strip() && self.share_input.capture.is_none() {
            self.share_input.edge = previous;
            self.apply_share_input();
            return false;
        }
        if let Some(path) = &self.share_input.path {
            let text = edge.map_or("", Edge::name);
            let _ = glide_config::write_atomic(path, text.as_bytes(), 0o600);
        }
        self.notify.notify_waiters();
        true
    }

    /// A phone that can take the cursor is here: only then is the strip on the edge, so a
    /// touch of that edge never grabs the pointer and keyboard for nobody.
    fn wants_strip(&self) -> bool {
        self.share_input.edge.is_some()
            && self.share_input.events.is_some()
            && self.share_input.receivers.iter().any(|id| self.senders.contains_key(id) && self.is_paired(id))
    }

    /// Shows or removes the strip as phones come and go.
    pub(super) fn refresh_share_input(&mut self) {
        match (self.wants_strip(), self.share_input.capture.is_some()) {
            (true, false) => self.apply_share_input(),
            (false, true) => {
                self.end_share_input();
                self.share_input.capture = None;
            }
            _ => {}
        }
    }

    /// The daemon's side: strip events go to `events` (the window never starts a strip).
    pub fn enable_share_input(&mut self, events: UnboundedSender<Captured>) {
        self.share_input.events = Some(events);
        self.apply_share_input();
    }

    fn apply_share_input(&mut self) {
        self.end_share_input();
        self.share_input.capture = None; // removes the old strip
        if !self.wants_strip() {
            return;
        }
        let (Some(edge), Some(events)) = (self.share_input.edge, self.share_input.events.clone()) else { return };
        self.share_input.capture = EdgeCapture::start(edge, move |event| {
            let _ = events.send(event);
        });
        if self.share_input.capture.is_some() {
            tracing::info!(edge = edge.name(), "the cursor strip is on the screen edge");
        }
        if self.share_input.capture.is_none() {
            tracing::warn!(
                "cannot put the cursor strip on the screen edge (needs layer-shell and pointer constraints)"
            );
        }
    }

    /// Something happened at the strip: forward it to the phone that has the cursor.
    pub fn on_captured(&mut self, event: &Captured) {
        if matches!(event, Captured::Closed) {
            self.leave_phone();
            self.share_input.capture = None;
            self.refresh_share_input();
            return;
        }
        let Some(edge) = self.share_input.edge else { return };
        if let Captured::Entered { along } = event {
            // The phone that had it last, else the first connected one that takes it.
            let usable = |id: &String| self.senders.contains_key(id) && self.is_paired(id);
            let target = self
                .share_input
                .target
                .clone()
                .filter(usable)
                .or_else(|| self.share_input.receivers.iter().filter(|id| usable(id)).min().cloned());
            let Some(target) = target else {
                // Nobody to take it: give the cursor straight back.
                if let Some(capture) = &self.share_input.capture {
                    capture.release(*along);
                }
                return;
            };
            tracing::info!(%target, along, "the cursor went over to the phone");
            self.share_input.target = Some(target);
        }
        if matches!(event, Captured::TakenBack) {
            self.leave_phone();
            return;
        }
        let Some(target) = self.share_input.target.clone() else { return };
        for packet in self.share_input.translator.packets(event, edge) {
            self.send_to_device(&target, packet);
        }
    }

    /// The phone gave the cursor back (`kdeconnect.shareinputdevices`).
    pub(super) fn on_input_returned(&mut self, device_id: &str, body: &serde_json::Value) {
        if self.share_input.target.as_deref() != Some(device_id) {
            return;
        }
        self.leave_phone();
        let key = if matches!(self.share_input.edge, Some(Edge::Left | Edge::Right)) {
            "releaseDeltay"
        } else {
            "releaseDeltax"
        };
        let along = body.get(key).and_then(serde_json::Value::as_i64).unwrap_or(0);
        tracing::info!(%device_id, along, "the phone gave the cursor back");
        if let Some(capture) = &self.share_input.capture {
            capture.release(i32::try_from(along.clamp(0, 100_000)).unwrap_or(0));
        }
    }

    fn leave_phone(&mut self) -> bool {
        let Some(target) = self.share_input.target.take() else { return false };
        if let Some(release) = self.share_input.translator.finish() {
            self.send_to_device(&target, release);
        }
        true
    }

    /// Hands the cursor back to this computer if a phone has it.
    pub(super) fn end_share_input(&mut self) {
        if self.leave_phone()
            && let Some(capture) = &self.share_input.capture
        {
            capture.release(0);
        }
    }
}
