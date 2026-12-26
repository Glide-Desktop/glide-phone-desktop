use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::{Arc, mpsc};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use xkbcommon::xkb;

use super::{Captured, Edge, TAKE_BACK_PUSH, into_phone};

enum Control {
    Release { along: i32 },
    Stop,
}

/// The running strip; dropping it removes the strip.
pub struct EdgeCapture {
    control: mpsc::Sender<Control>,
    wake: OwnedFd,
    pub edge: Edge,
}

impl EdgeCapture {
    /// Puts the strip on `edge`; None without a Wayland session or the needed protocols.
    pub fn start(edge: Edge, emit: impl Fn(Captured) + Send + Sync + 'static) -> Option<Self> {
        let mut fds = [0; 2];
        // SAFETY: pipe2 fills two fresh descriptors we then own.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return None;
        }
        // SAFETY: both descriptors were just created and are owned here only.
        let (wake_read, wake) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let (control, receiver) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("glide-phone-edge".into())
            .spawn(move || {
                let emit = Arc::new(emit);
                let events = emit.clone();
                if run(edge, Box::new(move |event| events(event)), &receiver, &wake_read, &ready_tx) {
                    emit(Captured::Closed);
                }
            })
            .ok()?;
        // Wait until the strip exists (or failed), so callers know whether it works.
        ready_rx.recv_timeout(std::time::Duration::from_secs(5)).ok().filter(|ok| *ok)?;
        Some(Self { control, wake, edge })
    }

    /// The phone gave the cursor back at `along` pixels along the edge.
    pub fn release(&self, along: i32) {
        let _ = self.control.send(Control::Release { along });
        self.poke();
    }

    fn poke(&self) {
        // SAFETY: a one-byte write to our own pipe.
        unsafe {
            libc::write(self.wake.as_raw_fd(), [1u8].as_ptr().cast(), 1);
        }
    }
}

impl Drop for EdgeCapture {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Stop);
        self.poke();
    }
}

struct Strip {
    edge: Edge,
    emit: Box<dyn Fn(Captured) + Send>,
    qh: QueueHandle<Strip>,
    shm: wl_shm::WlShm,
    seat: wl_seat::WlSeat,
    surface: wl_surface::WlSurface,
    layer: ZwlrLayerSurfaceV1,
    constraints: ZwpPointerConstraintsV1,
    relative_manager: ZwpRelativePointerManagerV1,
    inhibit_manager: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    size: (u32, u32),
    buffer: Option<wl_buffer::WlBuffer>,
    locked: Option<ZwpLockedPointerV1>,
    relative: Option<ZwpRelativePointerV1>,
    inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    /// The lock was asked for at the edge; capture starts only once the compositor confirms it,
    /// so a pointer that slid off the strip first never leaves the keyboard with the phone.
    pending: Option<u32>,
    capturing: bool,
    /// Re-armed once the pointer leaves the strip after a hand-back.
    armed: bool,
    along: i32,
    /// How far the cursor went into the phone since it crossed (see [`into_phone`]).
    depth: f64,
    closed: bool,
    xkb_context: xkb::Context,
    xkb: Option<(xkb::State, xkb::State)>,
}

/// Runs the strip until it is stopped; true when it ended on its own.
fn run(
    edge: Edge, emit: Box<dyn Fn(Captured) + Send>, control: &mpsc::Receiver<Control>, wake: &OwnedFd,
    ready: &mpsc::Sender<bool>,
) -> bool {
    let Some((connection, mut queue, mut strip)) = setup(edge, emit) else {
        let _ = ready.send(false);
        return false;
    };
    // The compositor answers the first commit with a size; without it there is no strip.
    if queue.roundtrip(&mut strip).is_err() || strip.size == (0, 0) || strip.closed {
        let _ = ready.send(false);
        return false;
    }
    if ready.send(true).is_err() {
        return false;
    }
    loop {
        let _ = connection.flush();
        if let Some(guard) = queue.prepare_read() {
            let mut fds = [
                libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            ];
            // SAFETY: poll on two valid descriptors we hold for the duration of the call.
            unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if fds[0].revents & libc::POLLIN != 0 {
                if guard.read().is_err() {
                    return true;
                }
            } else {
                drop(guard);
            }
            let mut sink = [0u8; 64];
            // SAFETY: draining our own non-blocking pipe into a local buffer.
            while unsafe { libc::read(wake.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) } > 0 {}
        }
        if queue.dispatch_pending(&mut strip).is_err() || strip.closed {
            return true;
        }
        loop {
            match control.try_recv() {
                Ok(Control::Release { along }) => strip.end_capture(along),
                Ok(Control::Stop) | Err(mpsc::TryRecvError::Disconnected) => return false,
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
    }
}

type Setup = (Connection, wayland_client::EventQueue<Strip>, Strip);

fn setup(edge: Edge, emit: Box<dyn Fn(Captured) + Send>) -> Option<Setup> {
    let connection = Connection::connect_to_env().ok()?;
    let (globals, queue) = registry_queue_init::<Strip>(&connection).ok()?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ()).ok()?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).ok()?;
    let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=9, ()).ok()?;
    let layer_shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ()).ok()?;
    let constraints: ZwpPointerConstraintsV1 = globals.bind(&qh, 1..=1, ()).ok()?;
    let relative_manager: ZwpRelativePointerManagerV1 = globals.bind(&qh, 1..=1, ()).ok()?;
    let inhibit_manager: Option<ZwpKeyboardShortcutsInhibitManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

    let surface = compositor.create_surface(&qh, ());
    let layer = layer_shell.get_layer_surface(&surface, None, Layer::Overlay, "glide-phone-edge".into(), &qh, ());
    let anchor = match edge {
        Edge::Left => Anchor::Left | Anchor::Top | Anchor::Bottom,
        Edge::Right => Anchor::Right | Anchor::Top | Anchor::Bottom,
        Edge::Top => Anchor::Top | Anchor::Left | Anchor::Right,
        Edge::Bottom => Anchor::Bottom | Anchor::Left | Anchor::Right,
    };
    layer.set_anchor(anchor);
    if edge.vertical() {
        layer.set_size(1, 0);
    } else {
        layer.set_size(0, 1);
    }
    // Reach the very edge, also under panels that reserve space.
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    surface.commit();

    let strip = Strip {
        edge,
        emit,
        qh,
        shm,
        seat,
        surface,
        layer,
        constraints,
        relative_manager,
        inhibit_manager,
        pointer: None,
        keyboard: None,
        size: (0, 0),
        buffer: None,
        locked: None,
        relative: None,
        inhibitor: None,
        pending: None,
        capturing: false,
        armed: true,
        along: 0,
        depth: 0.0,
        closed: false,
        xkb_context: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
        xkb: None,
    };
    Some((connection, queue, strip))
}

impl Strip {
    /// The pointer reached the edge: ask for the lock (capture starts on `locked`).
    fn request_capture(&mut self, serial: u32, along: i32) {
        let Some(pointer) = self.pointer.clone() else { return };
        self.locked =
            Some(self.constraints.lock_pointer(&self.surface, &pointer, None, Lifetime::Persistent, &self.qh, ()));
        self.relative = Some(self.relative_manager.get_relative_pointer(&pointer, &self.qh, ()));
        self.surface.commit();
        self.pending = Some(serial);
        self.armed = false;
        self.along = along;
    }

    /// The pointer left the strip before the lock held: forget it, the cursor stays here.
    fn cancel_request(&mut self) {
        self.pending = None;
        self.drop_lock();
        self.armed = true;
    }

    fn start_capture(&mut self, serial: u32) {
        self.layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        self.inhibitor =
            self.inhibit_manager.as_ref().map(|m| m.inhibit_shortcuts(&self.surface, &self.seat, &self.qh, ()));
        self.surface.commit();
        if let Some(pointer) = &self.pointer {
            pointer.set_cursor(serial, None, 0, 0);
        }
        self.capturing = true;
        self.depth = 0.0;
        (self.emit)(Captured::Entered { along: self.along });
    }

    fn drop_lock(&mut self) {
        if let Some(locked) = self.locked.take() {
            locked.destroy();
        }
        if let Some(relative) = self.relative.take() {
            relative.destroy();
        }
    }

    /// This computer takes the cursor back without the phone.
    fn take_back(&mut self) {
        let along = self.along;
        self.end_capture(along);
        (self.emit)(Captured::TakenBack);
    }

    fn end_capture(&mut self, along: i32) {
        if !self.capturing {
            return;
        }
        self.capturing = false;
        if let Some(locked) = self.locked.take() {
            // Put the cursor back where the phone let it go.
            let (w, h) = (f64::from(self.size.0.max(1)), f64::from(self.size.1.max(1)));
            let along = f64::from(along.max(0));
            let (x, y) = if self.edge.vertical() { (0.5, along.min(h - 1.0)) } else { (along.min(w - 1.0), 0.5) };
            locked.set_cursor_position_hint(x, y);
            self.surface.commit();
            locked.destroy();
        }
        self.drop_lock();
        if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
        }
        self.layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        self.surface.commit();
    }

    fn draw(&mut self) {
        let (w, h) = self.size;
        if w == 0 || h == 0 {
            return;
        }
        let stride = w * 4;
        let len = (stride * h) as usize;
        // SAFETY: memfd_create with a static NUL-terminated name.
        let raw = unsafe { libc::memfd_create(c"glide-edge".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return;
        }
        // SAFETY: `raw` is a fresh descriptor we own.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // A zero-filled file is fully transparent ARGB; it still receives input.
        if std::fs::File::from(fd.try_clone().expect("dup")).set_len(len as u64).is_err() {
            return;
        }
        let pool = self.shm.create_pool(fd.as_fd(), i32::try_from(len).unwrap_or(i32::MAX), &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            i32::try_from(w).unwrap_or(1),
            i32::try_from(h).unwrap_or(1),
            i32::try_from(stride).unwrap_or(4),
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );
        pool.destroy();
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        if let Some(old) = self.buffer.replace(buffer) {
            old.destroy();
        }
    }

    fn key(&mut self, key: u32) {
        let Some((state, base)) = &self.xkb else { return };
        let code = xkb::Keycode::new(key + 8);
        let sym = state.key_get_one_sym(code).raw();
        let active = |name: &str| state.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE);
        let (ctrl, alt, shift, logo) = (
            active(xkb::MOD_NAME_CTRL),
            active(xkb::MOD_NAME_ALT),
            active(xkb::MOD_NAME_SHIFT),
            active(xkb::MOD_NAME_LOGO),
        );
        if ctrl && alt && sym == xkb::keysyms::KEY_Escape {
            // The way out that always works, even if the phone never answers.
            self.take_back();
            return;
        }
        let event = Captured::Key {
            sym,
            text: state.key_get_utf8(code),
            base: base.key_get_utf8(code),
            ctrl,
            alt,
            shift,
            logo,
        };
        (self.emit)(event);
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Strip {
    fn event(
        _: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Strip: wl_compositor::WlCompositor);
delegate_noop!(Strip: ignore wl_shm::WlShm);
delegate_noop!(Strip: wl_shm_pool::WlShmPool);
delegate_noop!(Strip: ignore wl_buffer::WlBuffer);
delegate_noop!(Strip: ignore wl_surface::WlSurface);
delegate_noop!(Strip: ZwlrLayerShellV1);
delegate_noop!(Strip: ZwpPointerConstraintsV1);
delegate_noop!(Strip: ZwpRelativePointerManagerV1);
delegate_noop!(Strip: ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(Strip: ignore ZwpKeyboardShortcutsInhibitorV1);

impl Dispatch<wl_seat::WlSeat, ()> for Strip {
    fn event(
        strip: &mut Self, seat: &wl_seat::WlSeat, event: wl_seat::Event, (): &(), _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            if caps.contains(wl_seat::Capability::Pointer) && strip.pointer.is_none() {
                strip.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && strip.keyboard.is_none() {
                strip.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Strip {
    fn event(
        strip: &mut Self, layer: &ZwlrLayerSurfaceV1, event: zwlr_layer_surface_v1::Event, (): &(), _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer.ack_configure(serial);
                let size = (width.max(1), height.max(1));
                if size == strip.size {
                    strip.surface.commit();
                } else {
                    strip.size = size;
                    strip.draw();
                }
            }
            zwlr_layer_surface_v1::Event::Closed => strip.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Strip {
    fn event(
        strip: &mut Self, pointer: &wl_pointer::WlPointer, event: wl_pointer::Event, (): &(), _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { serial, surface, surface_x, surface_y } if surface == strip.surface => {
                if strip.capturing {
                    pointer.set_cursor(serial, None, 0, 0);
                } else if strip.armed && strip.pending.is_none() {
                    #[allow(clippy::cast_possible_truncation)]
                    let along = if strip.edge.vertical() { surface_y } else { surface_x } as i32;
                    strip.request_capture(serial, along);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                if strip.capturing {
                    // The compositor moved the pointer away: the cursor is this screen's again.
                    strip.take_back();
                    strip.armed = true;
                } else if strip.pending.is_some() {
                    strip.cancel_request();
                } else {
                    strip.armed = true;
                }
            }
            wl_pointer::Event::Button { button, state: WEnum::Value(state), .. } if strip.capturing => {
                (strip.emit)(Captured::Button { code: button, pressed: state == wl_pointer::ButtonState::Pressed });
            }
            wl_pointer::Event::Axis { axis: WEnum::Value(axis), value, .. } if strip.capturing => {
                let (dx, dy) = if axis == wl_pointer::Axis::HorizontalScroll { (value, 0.0) } else { (0.0, value) };
                (strip.emit)(Captured::Scroll { dx, dy });
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for Strip {
    fn event(
        strip: &mut Self, _: &ZwpRelativePointerV1, event: zwp_relative_pointer_v1::Event, (): &(), _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event
            && strip.capturing
        {
            strip.depth += into_phone(strip.edge, dx, dy);
            if strip.depth <= -TAKE_BACK_PUSH {
                // Pushed back far past where the phone should have let go: it isn't answering.
                strip.take_back();
                return;
            }
            (strip.emit)(Captured::Motion { dx, dy });
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for Strip {
    fn event(
        strip: &mut Self, _: &ZwpLockedPointerV1, event: zwp_locked_pointer_v1::Event, (): &(), _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => {
                if let Some(serial) = strip.pending.take() {
                    strip.start_capture(serial);
                }
            }
            // The compositor ended the lock (another window took focus, ...): stop sending.
            zwp_locked_pointer_v1::Event::Unlocked if strip.capturing => strip.take_back(),
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Strip {
    fn event(
        strip: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, (): &(), _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } => {
                // SAFETY: the compositor's keymap fd, mapped read-only for `size` bytes.
                let keymap = unsafe {
                    xkb::Keymap::new_from_fd(
                        &strip.xkb_context,
                        fd,
                        size as usize,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    )
                };
                if let Ok(Some(keymap)) = keymap {
                    strip.xkb = Some((xkb::State::new(&keymap), xkb::State::new(&keymap)));
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                if let Some((state, base)) = strip.xkb.as_mut() {
                    state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                    base.update_mask(0, 0, 0, 0, 0, group);
                }
            }
            wl_keyboard::Event::Key { key, state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. }
                if strip.capturing =>
            {
                strip.key(key);
            }
            _ => {}
        }
    }
}
