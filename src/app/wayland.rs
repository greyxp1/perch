use super::{App, Pin, Seat, Work, editor::Clip, hud, worker::Worker};
use crate::shm::Frame;
use crate::{Result, ipc};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Write,
    os::fd::{AsFd, OwnedFd},
    os::unix::fs::FileExt,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager,
        wl_data_offer, wl_data_source, wl_keyboard, wl_pointer, wl_region, wl_registry, wl_seat,
        wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::{
    wp::cursor_shape::v1::client::{
        wp_cursor_shape_device_v1::{self, Shape},
        wp_cursor_shape_manager_v1,
    },
    wp::viewporter::client::{wp_viewport, wp_viewporter},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};
use xkb::keysyms;
use xkbcommon::xkb;

/// A buffer showing the pixels in `file`.
pub(super) fn buffer<U: Send + Sync + 'static>(
    shm: &wl_shm::WlShm,
    file: &File,
    (width, height): (i32, i32),
    abgr: bool,
    qh: &QueueHandle<App>,
    data: U,
) -> wl_buffer::WlBuffer
where
    App: Dispatch<wl_buffer::WlBuffer, U>,
{
    let format = if abgr {
        wl_shm::Format::Abgr8888
    } else {
        wl_shm::Format::Argb8888
    };
    let pool = shm.create_pool(file.as_fd(), width * height * 4, qh, ());
    let buffer = pool.create_buffer(0, width, height, width * 4, format, qh, data);
    pool.destroy();
    buffer
}

/// Implements `Dispatch` for `App` with a handler taking the state, proxy, event, user data and queue.
macro_rules! dispatch {
    ($proxy:ty, $data:ty, $handler:expr) => {
        impl Dispatch<$proxy, $data> for App {
            fn event(
                state: &mut Self,
                proxy: &$proxy,
                event: <$proxy as Proxy>::Event,
                data: &$data,
                _: &Connection,
                qh: &QueueHandle<Self>,
            ) {
                let handler: fn(
                    &mut Self,
                    &$proxy,
                    <$proxy as Proxy>::Event,
                    &$data,
                    &QueueHandle<Self>,
                ) = $handler;
                handler(state, proxy, event, data, qh);
            }
        }
    };
}
dispatch!(
    wl_registry::WlRegistry,
    (),
    |state, registry, event, _, qh| {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" if version >= 4 => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_subcompositor" => state.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" if version >= 4 => {
                    state.wm_base = Some(registry.bind(name, 4, qh, ()))
                }
                "wp_viewporter" => state.viewporter = Some(registry.bind(name, 1, qh, ())),
                "wp_cursor_shape_manager_v1" => {
                    let manager: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 =
                        registry.bind(name, 1, qh, ());
                    for seat in state.seats.values_mut() {
                        seat.cursor =
                            (seat.pointer.as_ref()).map(|p| manager.get_pointer(p, qh, ()));
                    }
                    state.cursor_shapes = Some(manager);
                }
                "wl_seat" if version >= 5 => {
                    let wl: wl_seat::WlSeat = registry.bind(name, 5, qh, name);
                    let data_device = (state.data_manager.as_ref())
                        .map(|manager| manager.get_data_device(&wl, qh, name));
                    state.seats.insert(
                        name,
                        Seat {
                            wl,
                            pointer: None,
                            keyboard: None,
                            pin: None,
                            dock: false,
                            key_pin: None,
                            position: (0.0, 0.0),
                            dragging: false,
                            keys: None,
                            repeat_rate: 0,
                            repeat_delay: 0,
                            repeating: None,
                            notches: 0.0,
                            serial: 0,
                            data_device,
                            offer: None,
                            cursor: None,
                            enter: 0,
                            shape: None,
                            scroll: Default::default(),
                            wheel: Default::default(),
                        },
                    );
                }
                "wl_data_device_manager" if version >= 3 => {
                    let manager: wl_data_device_manager::WlDataDeviceManager =
                        registry.bind(name, 3, qh, ());
                    for (&name, seat) in &mut state.seats {
                        seat.data_device = Some(manager.get_data_device(&seat.wl, qh, name));
                    }
                    state.data_manager = Some(manager);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(seat) = state.seats.remove(&name) {
                    if let Some(cursor) = seat.cursor {
                        cursor.destroy();
                    }
                    if let Some(pointer) = seat.pointer {
                        pointer.release();
                    }
                    if let Some(keyboard) = seat.keyboard {
                        keyboard.release();
                    }
                    if let Some(offer) = seat.offer {
                        offer.destroy();
                    }
                    if let Some(device) = seat.data_device {
                        device.release();
                    }
                    seat.wl.release();
                }
            }
            _ => {}
        }
    }
);

dispatch!(wl_shm::WlShm, (), |state, _, event, _, _| {
    if let wl_shm::Event::Format {
        format: WEnum::Value(wl_shm::Format::Abgr8888),
    } = event
    {
        state.abgr = true;
    }
});

dispatch!(xdg_wm_base::XdgWmBase, (), |_, wm, event, _, _| {
    if let xdg_wm_base::Event::Ping { serial } = event {
        wm.pong(serial);
    }
});

dispatch!(
    xdg_surface::XdgSurface,
    u64,
    |state, surface, event, id, _| {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            if let Some(pin) = state.pins.get_mut(id).filter(|pin| !pin.configured) {
                pin.configured = true;
                pin.constraints();
                pin.work = Work::Render;
            }
        }
    }
);

dispatch!(xdg_toplevel::XdgToplevel, u64, |state, _, event, id, _| {
    match event {
        xdg_toplevel::Event::Close => state.request_close(*id),
        xdg_toplevel::Event::ConfigureBounds { width, height } if width > 0 && height > 0 => {
            if let Some(pin) = state.pins.get_mut(id).filter(|pin| !pin.configured) {
                pin.bounds = (width, height);
                pin.initial_size();
            }
        }
        _ => {}
    }
});

dispatch!(wl_seat::WlSeat, u32, |state, _, event, name, qh| {
    let Some(seat) = state.seats.get_mut(name) else {
        return;
    };
    if let wl_seat::Event::Capabilities {
        capabilities: WEnum::Value(capabilities),
    } = event
    {
        if capabilities.contains(wl_seat::Capability::Pointer) {
            if seat.pointer.is_none() {
                let pointer = seat.wl.get_pointer(qh, *name);
                seat.cursor =
                    (state.cursor_shapes.as_ref()).map(|m| m.get_pointer(&pointer, qh, ()));
                seat.pointer = Some(pointer);
            }
        } else {
            if let Some(cursor) = seat.cursor.take() {
                cursor.destroy();
            }
            if let Some(pointer) = seat.pointer.take() {
                pointer.release();
            }
            seat.pin = None;
            seat.dragging = false;
        }
        if capabilities.contains(wl_seat::Capability::Keyboard) {
            if seat.keyboard.is_none() {
                seat.keyboard = Some(seat.wl.get_keyboard(qh, *name));
            }
        } else {
            if let Some(keyboard) = seat.keyboard.take() {
                keyboard.release();
            }
            seat.key_pin = None;
            seat.keys = None;
            seat.repeating = None;
        }
    }
});

dispatch!(wl_pointer::WlPointer, u32, |state, _, event, name, _| {
    let Some(seat) = state.seats.get_mut(name) else {
        return;
    };
    let moved = matches!(
        event,
        wl_pointer::Event::Enter { .. }
            | wl_pointer::Event::Motion { .. }
            | wl_pointer::Event::Button { .. }
    );
    match event {
        wl_pointer::Event::Enter {
            serial,
            surface,
            surface_x,
            surface_y,
            ..
        } => {
            let dock = surface.data::<hud::DockOf>();
            (seat.pin, seat.dock) = (
                surface.data::<u64>().or(dock.map(|d| &d.0)).copied(),
                dock.is_some(),
            );
            let origin = origin(&state.pins, seat);
            seat.position = (surface_x + origin.0, surface_y + origin.1);
            (seat.enter, seat.shape) = (serial, None);
        }
        wl_pointer::Event::Leave { .. } => {
            let pin = seat.pin.take();
            (seat.shape, seat.dock) = (None, false);
            seat.dragging = false;
            if let Some(id) = pin {
                state.edit_leave(id);
            }
        }
        wl_pointer::Event::Motion {
            surface_x,
            surface_y,
            ..
        } => {
            let (old, origin) = (seat.position, origin(&state.pins, seat));
            seat.position = (surface_x + origin.0, surface_y + origin.1);
            let (pin, dragging, position, mods) =
                (seat.pin, seat.dragging, seat.position, mods(seat));
            if let Some(id) = pin
                && state.editing(id)
            {
                state.edit_motion(id, position, mods);
            } else if dragging && let Some(pin) = pin.and_then(|id| state.pins.get_mut(&id)) {
                pin.pan((position.0 - old.0, position.1 - old.1));
            }
        }
        wl_pointer::Event::Button {
            serial,
            button,
            state: WEnum::Value(pressed),
            ..
        } => {
            seat.serial = serial;
            let Some(id) = seat.pin else {
                return;
            };
            let (position, wl, (shift, _)) = (seat.position, seat.wl.clone(), mods(seat));
            let pressed = pressed == wl_pointer::ButtonState::Pressed;
            let editing = state.editing(id);
            match button {
                0x110 if !pressed => {
                    state.seats.get_mut(name).unwrap().dragging = false;
                    state.edit_release(id, position);
                }
                0x110 if editing && state.edit_press(id, position, shift) => {}
                0x110 => {
                    if let Some(pin) = state.pins.get_mut(&id) {
                        if pin.inspect {
                            // Panning takes over from a zoom animation where it is.
                            pin.stop();
                            let seat = state.seats.get_mut(name).unwrap();
                            seat.dragging = true;
                            seat.wheel.reset();
                        } else {
                            pin.toplevel._move(&wl, serial);
                        }
                    }
                }
                0x111 if pressed && editing => state.edit_back(id),
                0x111 if pressed => state.request_close(id),
                _ => {}
            }
        }
        wl_pointer::Event::AxisSource {
            axis_source: WEnum::Value(source),
        } => seat.scroll.wheel = source == wl_pointer::AxisSource::Wheel,
        wl_pointer::Event::AxisDiscrete {
            axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
            discrete,
        } => seat.scroll.steps += discrete,
        wl_pointer::Event::Axis {
            axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
            value,
            ..
        } => seat.scroll.value += value,
        wl_pointer::Event::Frame => {
            let scroll = std::mem::take(&mut seat.scroll);
            if let Some(id) = seat
                .pin
                .filter(|id| state.pins.get(id).is_some_and(Pin::editing))
            {
                // Smooth scrolling steps once per wheel detent's worth of distance.
                let steps = if scroll.steps != 0 {
                    seat.notches = 0.0;
                    scroll.steps
                } else {
                    seat.notches += scroll.value / 15.0;
                    let whole = seat.notches.trunc();
                    seat.notches -= whole;
                    whole as i32
                };
                let (position, (shift, _)) = (seat.position, mods(seat));
                if steps != 0 {
                    state.edit_scroll(id, position, steps, shift);
                    state.update_cursor(*name);
                }
                return;
            }
            if scroll.value != 0.0
                && let Some(pin) = seat.pin.and_then(|id| state.pins.get_mut(&id))
                && !pin.editing()
            {
                if pin.inspect {
                    if !seat.dragging {
                        let delta = seat.wheel.delta(&scroll, Instant::now());
                        pin.zoom_by((-delta * 0.0006).exp(), seat.position);
                    }
                } else {
                    pin.zoom(scroll.value);
                }
                state.update_cursor(*name);
            }
        }
        _ => {}
    }
    if moved {
        state.update_cursor(*name);
    }
});
dispatch!(wl_keyboard::WlKeyboard, u32, |state, _, event, name, qh| {
    let Some(seat) = state.seats.get_mut(name) else {
        return;
    };
    match event {
        wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } => {
            seat.keys = None;
            seat.repeating = None;
            let mut bytes = vec![0; (size as usize).min(16 * 1024 * 1024)];
            if size <= 16 * 1024 * 1024
                && File::from(fd).read_exact_at(&mut bytes, 0).is_ok()
                && let Ok(text) = String::from_utf8(bytes)
            {
                let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
                if let Some(keymap) = xkb::Keymap::new_from_string(
                    &context,
                    text.trim_end_matches('\0').to_owned(),
                    xkb::KEYMAP_FORMAT_TEXT_V1,
                    xkb::KEYMAP_COMPILE_NO_FLAGS,
                ) {
                    seat.keys = Some(xkb::State::new(&keymap));
                }
            }
        }
        wl_keyboard::Event::RepeatInfo { rate, delay } => {
            seat.repeat_rate = rate.max(0);
            seat.repeat_delay = delay.max(0);
            if rate <= 0 {
                seat.repeating = None;
            }
        }
        wl_keyboard::Event::Modifiers {
            mods_depressed,
            mods_latched,
            mods_locked,
            group,
            ..
        } => {
            if let Some(keys) = &mut seat.keys {
                keys.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
            }
        }
        wl_keyboard::Event::Enter { surface, .. } => {
            seat.repeating = None;
            seat.key_pin = surface.data::<u64>().copied();
        }
        wl_keyboard::Event::Leave { .. } => {
            seat.repeating = None;
            // A held compare key would otherwise stay down.
            if let Some(id) = seat.key_pin.take() {
                state.compare(id, false);
            }
        }
        wl_keyboard::Event::Key {
            serial,
            key,
            state: WEnum::Value(pressed),
            ..
        } => {
            seat.serial = serial;
            if pressed == wl_keyboard::KeyState::Released {
                if seat.repeating.is_some_and(|(held, ..)| held == key) {
                    seat.repeating = None;
                }
                let symbol = (seat.keys.as_ref())
                    .and_then(|keys| Some(keys.key_get_one_sym(key.checked_add(8)?.into()).raw()));
                if let (Some(id), Some(symbol)) = (seat.key_pin, symbol)
                    && state.editing(id)
                {
                    state.edit_key_release(id, symbol);
                }
            } else if let Some(id) = seat.key_pin {
                let symbol = seat.keys.as_ref().and_then(|keys| {
                    key.checked_add(8).map(|code| {
                        (
                            keys.key_get_one_sym(code.into()).raw(),
                            keys.get_keymap().key_repeats(code.into()),
                            (
                                keys.mod_name_is_active(
                                    xkb::MOD_NAME_CTRL,
                                    xkb::STATE_MODS_EFFECTIVE,
                                ),
                                keys.mod_name_is_active(
                                    xkb::MOD_NAME_SHIFT,
                                    xkb::STATE_MODS_EFFECTIVE,
                                ),
                            ),
                        )
                    })
                });
                if let Some((symbol, repeats, mods)) = symbol {
                    if repeats {
                        seat.repeating = None;
                    }
                    if matches!(
                        symbol,
                        keysyms::KEY_Left
                            | keysyms::KEY_Right
                            | keysyms::KEY_Up
                            | keysyms::KEY_Down
                    ) && repeats
                        && seat.repeat_rate > 0
                    {
                        seat.repeating = Some((
                            key,
                            symbol,
                            mods.1,
                            Instant::now() + Duration::from_millis(seat.repeat_delay as u64),
                        ));
                    }
                    state.key(id, symbol, mods, *name, qh);
                }
            }
        }
        _ => {}
    }
});
dispatch!(wl_callback::WlCallback, u64, |state, callback, _, id, _| {
    if let Some(pin) = state.pins.get_mut(id)
        && let Some((current, start)) = &pin.callback
        && current == callback
    {
        pin.visible = start.elapsed() < Duration::from_millis(250);
        pin.callback = None;
    }
});

impl Dispatch<wl_data_device::WlDataDevice, u32> for App {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Perch never pastes, so each offer is destroyed once a newer one has replaced it.
        if let wl_data_device::Event::DataOffer { id } = event {
            match state.seats.get_mut(name) {
                Some(seat) => {
                    if let Some(old) = seat.offer.replace(id) {
                        old.destroy();
                    }
                }
                None => id.destroy(),
            }
        }
    }
    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}
dispatch!(
    wl_data_source::WlDataSource,
    Arc<Clip>,
    |state, source, event, clip, _| {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                // A slow paste target only holds up this thread.
                let clip = clip.clone();
                let _ = std::thread::Builder::new()
                    .name("perch-paste".into())
                    .spawn(move || {
                        let flags = rustix::fs::fcntl_getfl(&fd);
                        if let Ok(flags) = flags {
                            let _ =
                                rustix::fs::fcntl_setfl(&fd, flags - rustix::fs::OFlags::NONBLOCK);
                        }
                        if let Some(bytes) = clip.wait() {
                            let _ = File::from(fd).write_all(&bytes);
                        }
                    });
            }
            wl_data_source::Event::Cancelled => {
                if state.clipboard.as_ref() == Some(source) {
                    state.clipboard = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
);
delegate_noop!(App: ignore wl_data_offer::WlDataOffer);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: wl_subcompositor::WlSubcompositor);
delegate_noop!(App: wl_subsurface::WlSubsurface);
delegate_noop!(App: ignore wl_region::WlRegion);
dispatch!(
    wl_callback::WlCallback,
    hud::DockOf,
    |state, callback, _, dock, _| {
        if let Some(dock) = state.pins.get_mut(&dock.0).and_then(|p| p.dock.as_mut())
            && dock.callback.as_ref().is_some_and(|(c, _)| c == callback)
        {
            dock.callback = None;
        }
    }
);
dispatch!(wl_surface::WlSurface, u64, |state, _, event, id, _| {
    if let wl_surface::Event::PreferredBufferScale { factor } = event
        && let Some(pin) = state.pins.get_mut(id)
        && pin.scale != factor.max(1)
    {
        pin.scale = factor.max(1);
        pin.invalidate();
    }
});
// The dock draws at the scale of its pin, so its surface needs no events.
dispatch!(wl_surface::WlSurface, hud::DockOf, |_, _, _, _, _| {});
// Base buffers keep their frame, which tells whether the frame is already attached.
dispatch!(wl_buffer::WlBuffer, Arc<Frame>, |_, _, _, _, _| {});
// Release is the only buffer event.
dispatch!(wl_buffer::WlBuffer, hud::Busy, |_, _, _, busy, _| busy
    .store(false, Ordering::Relaxed));
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wp_viewporter::WpViewporter);
delegate_noop!(App: ignore wp_viewport::WpViewport);
delegate_noop!(App: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(App: wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);

/// Where the surface under the pointer of `seat` sits relative to the image of its pin.
fn origin(pins: &BTreeMap<u64, Pin>, seat: &Seat) -> (f64, f64) {
    match seat.pin.and_then(|id| pins.get(&id)).filter(|_| seat.dock) {
        Some(pin) => {
            let (x, y) = pin.dock_origin();
            (f64::from(x), f64::from(y))
        }
        None => (0.0, 0.0),
    }
}

/// Whether Shift and Alt are held on `seat`.
fn mods(seat: &Seat) -> (bool, bool) {
    seat.keys.as_ref().map_or((false, false), |keys| {
        let active = |name| keys.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE);
        (active(xkb::MOD_NAME_SHIFT), active(xkb::MOD_NAME_ALT))
    })
}

impl App {
    /// Shows the cursor that fits the pointer position of seat `name`.
    fn update_cursor(&mut self, name: u32) {
        let Some(seat) = self.seats.get(&name).filter(|s| s.cursor.is_some()) else {
            return;
        };
        let (Some(id), position, dragging) = (seat.pin, seat.position, seat.dragging) else {
            return;
        };
        let zoomed = (self.pins.get(&id))
            .is_some_and(|pin| pin.inspect && pin.zoom > pin.zoom_range().0 * (1.0 + 1e-9));
        let shape = if self.editing(id) {
            self.edit_cursor(id, position)
        } else if zoomed && dragging {
            Shape::Grabbing
        } else if zoomed {
            Shape::Grab
        } else {
            Shape::Default
        };
        let seat = self.seats.get_mut(&name).unwrap();
        if seat.shape != Some(shape)
            && let Some(cursor) = &seat.cursor
        {
            cursor.set_shape(seat.enter, shape);
            seat.shape = Some(shape);
        }
    }
}

pub fn run() -> Result<()> {
    image_extras::register();
    let connection =
        Connection::connect_to_env().map_err(|e| format!("cannot connect to Wayland: {e}"))?;
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    let _registry = connection.display().get_registry(&qh, ());
    let mut app = App::default();
    queue.roundtrip(&mut app)?;
    queue.roundtrip(&mut app)?;
    if app.compositor.is_none()
        || app.shm.is_none()
        || app.wm_base.is_none()
        || app.subcompositor.is_none()
        || app.viewporter.is_none()
        || app.seats.is_empty()
    {
        return Err("required Wayland protocols are unavailable".into());
    }
    app.worker = Some(Worker::new(!app.abgr)?);
    let server = ipc::server().map_err(|e| format!("cannot create daemon socket: {e}"))?;
    let mut clients = Vec::<OwnedFd>::new();
    loop {
        queue.dispatch_pending(&mut app)?;
        app.complete(&qh);
        let timeout = app.schedule(&qh);
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let writable = match connection.flush() {
            Ok(()) => false,
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                true
            }
            Err(e) => return Err(e.into()),
        };
        let mut fds = vec![
            PollFd::from_borrowed_fd(
                connection.as_fd(),
                PollFlags::IN
                    | if writable {
                        PollFlags::OUT
                    } else {
                        PollFlags::empty()
                    },
            ),
            PollFd::from_borrowed_fd(
                server.as_fd(),
                if clients.len() + app.pending.len() < ipc::MAX_CLIENTS {
                    PollFlags::IN
                } else {
                    PollFlags::empty()
                },
            ),
            PollFd::from_borrowed_fd(app.worker.as_ref().unwrap().wake.as_fd(), PollFlags::IN),
        ];
        let pending_ids: Vec<_> = app.pending.keys().copied().collect();
        fds.extend(
            clients
                .iter()
                .map(|client| PollFd::from_borrowed_fd(client.as_fd(), PollFlags::IN)),
        );
        fds.extend(
            app.pending
                .values()
                .map(|pending| PollFd::from_borrowed_fd(pending.fd.as_fd(), PollFlags::empty())),
        );
        let wait = timeout.map(Timespec::try_from).transpose()?;
        match poll(&mut fds, wait.as_ref()) {
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let events: Vec<_> = fds.into_iter().map(|fd| fd.revents()).collect();
        let (client_events, pending_events) = events[3..].split_at(clients.len());
        let errors = PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL;
        if events[0].intersects(errors) {
            return Err("Wayland connection closed".into());
        }
        if events[1].intersects(errors) {
            return Err("daemon socket closed".into());
        }
        if events[2].intersects(errors) {
            return Err("image worker disconnected".into());
        }
        if events[0].contains(PollFlags::IN) {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            };
            queue.dispatch_pending(&mut app)?;
        } else {
            drop(guard);
        }
        for (id, event) in pending_ids.into_iter().zip(pending_events).rev() {
            if event.intersects(errors) {
                app.fail_request(id);
            }
        }
        for (index, event) in client_events.iter().enumerate().rev() {
            if !event.intersects(PollFlags::IN | errors) {
                continue;
            }
            let result = if event.intersects(PollFlags::ERR | PollFlags::NVAL) {
                Err("client disconnected".into())
            } else {
                ipc::receive(&clients[index])
            };
            match result {
                Ok(None) => {}
                Ok(Some(images)) => app.open_images(images, clients.remove(index)),
                Err(error) => {
                    eprintln!("perch: {error}");
                    let _ = ipc::reply(&clients.remove(index), false);
                }
            }
        }
        if events[1].contains(PollFlags::IN) {
            match ipc::accept(&server) {
                Ok(fd) => clients.push(fd),
                Err(Errno::AGAIN | Errno::INTR | Errno::ACCESS) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}
