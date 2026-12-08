//! Native Wayland input-method client for compositors exposing input-method-v2.

mod indicator;
mod keyboard;
mod popup;

use std::collections::HashSet;
use std::error::Error;
use std::os::fd::AsFd;
use std::sync::Arc;

use calloop::signals::{Signal, Signals};
use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2 as grab, zwp_input_method_manager_v2 as manager,
    zwp_input_method_v2 as im, zwp_input_popup_surface_v2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1 as virtual_manager, zwp_virtual_keyboard_v1 as virtual_keyboard,
};

use crate::session::{CONTROL_MASK, MOD1_MASK, SUPER_MASK};
use crate::{Effect, Lexicon, Session, UserDict, View};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Client {
    method: im::ZwpInputMethodV2,
    virtual_keyboard: virtual_keyboard::ZwpVirtualKeyboardV1,
    grab: Option<grab::ZwpInputMethodKeyboardGrabV2>,
    keyboard: Option<keyboard::Keymap>,
    forwarded: HashSet<u32>,
    popup: popup::Popup,
    session: Session,
    serial: u32,
    last_key_time: u32,
    active: bool,
    focus_changed: bool,
    sensitive: bool,
    mode: tokio::sync::watch::Sender<bool>,
    failure: Option<Box<dyn Error>>,
    stopping: bool,
}

pub fn run() -> Result<()> {
    let mut event_loop = EventLoop::<Client>::try_new()?;
    let loop_handle = event_loop.handle();
    loop_handle.insert_source(
        Signals::new(&[Signal::SIGINT, Signal::SIGTERM])?,
        |_, _, client| {
            client.stopping = true;
        },
    )?;
    let connection = Connection::connect_to_env()?;
    let (globals, queue) = registry_queue_init::<Client>(&connection)?;
    let handle = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ())?;
    let compositor: wl_compositor::WlCompositor = globals.bind(&handle, 1..=4, ())?;
    let shm: wl_shm::WlShm = globals.bind(&handle, 1..=1, ())?;
    let manager: manager::ZwpInputMethodManagerV2 = globals.bind(&handle, 1..=1, ())?;
    let virtual_manager: virtual_manager::ZwpVirtualKeyboardManagerV1 =
        globals.bind(&handle, 1..=1, ())?;
    let method = manager.get_input_method(&seat, &handle, ());
    let virtual_keyboard = virtual_manager.create_virtual_keyboard(&seat, &handle, ());
    let popup = popup::Popup::new(
        compositor.create_surface(&handle, ()),
        shm,
        &method,
        &handle,
    )?;

    let (mode, updates) = tokio::sync::watch::channel(false);
    if let Err(error) = std::thread::Builder::new()
        .name("waypinyin-indicator".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(indicator::run(updates)),
                Err(error) => eprintln!("waypinyin: status indicator: {error}"),
            }
        })
    {
        eprintln!("waypinyin: status indicator: {error}");
    }

    let mut client = Client {
        method,
        virtual_keyboard,
        grab: None,
        keyboard: None,
        forwarded: HashSet::new(),
        popup,
        session: Session::with_user(Arc::new(Lexicon::load()), UserDict::load()),
        serial: 0,
        last_key_time: 0,
        active: false,
        focus_changed: false,
        sensitive: false,
        mode,
        failure: None,
        stopping: false,
    };
    WaylandSource::new(connection.clone(), queue).insert(loop_handle)?;
    while !client.stopping && client.failure.is_none() {
        event_loop.dispatch(None, &mut client)?;
    }
    client.release_grab();
    client.popup.hide();
    connection.flush()?;
    client.failure.map_or(Ok(()), Err)
}

impl Client {
    fn release_grab(&mut self) {
        for key in self.forwarded.drain() {
            self.virtual_keyboard.key(
                self.last_key_time,
                key,
                wl_keyboard::KeyState::Released as u32,
            );
        }
        if let Some(grab) = self.grab.take() {
            grab.release();
        }
        self.keyboard = None;
    }

    fn done(&mut self, handle: &QueueHandle<Self>) {
        self.serial = self.serial.wrapping_add(1);
        if self.focus_changed || self.sensitive {
            self.session.reset();
            self.session.clear_ranking_context();
            self.popup.hide();
            self.focus_changed = false;
        }
        if self.active && !self.sensitive {
            if self.grab.is_none() {
                self.grab = Some(self.method.grab_keyboard(handle, ()));
            }
        } else {
            self.release_grab();
        }
    }

    fn show(&mut self, view: View, commit: Option<&str>, handle: &QueueHandle<Self>) {
        // Keep composition in the popup. Some clients insert the inline preedit
        // into their document when the candidate arrives.
        if let Some(text) = commit {
            self.method.commit_string(text.to_owned());
            self.method.commit(self.serial);
        }
        if let Err(error) = self.popup.update(&view, handle) {
            self.failure = Some(error);
        }
    }

    fn key(
        &mut self,
        time: u32,
        key: u32,
        state: wl_keyboard::KeyState,
        handle: &QueueHandle<Self>,
    ) {
        self.last_key_time = time;
        if state == wl_keyboard::KeyState::Released {
            if self.forwarded.remove(&key) {
                self.virtual_keyboard.key(time, key, state as u32);
            }
            return;
        }
        let Some(keymap) = &self.keyboard else { return };
        let (symbol, modifiers) = keymap.translate(key);
        if symbol == u32::from(b' ') && modifiers == CONTROL_MASK {
            self.mode.send_modify(|chinese| *chinese = !*chinese);
            if let Effect::Update(view) = self.session.reset() {
                self.show(view, None, handle);
            }
            return;
        }

        let effect = if *self.mode.borrow() {
            self.session.handle(symbol, modifiers)
        } else {
            Effect::Ignore
        };
        match effect {
            Effect::Ignore => {}
            Effect::Forward(view) => self.show(view, None, handle),
            Effect::Update(view) => {
                self.show(view, None, handle);
                return;
            }
            Effect::Commit { text, next } => {
                self.show(next, Some(&text), handle);
                return;
            }
        }
        self.forwarded.insert(key);
        self.virtual_keyboard.key(time, key, state as u32);
    }
}

impl Dispatch<im::ZwpInputMethodV2, ()> for Client {
    fn event(
        client: &mut Self,
        _: &im::ZwpInputMethodV2,
        event: im::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        match event {
            im::Event::Activate => {
                client.active = true;
                client.focus_changed = true;
                client.sensitive = false;
            }
            im::Event::Deactivate => {
                client.active = false;
                client.focus_changed = true;
            }
            im::Event::ContentType { hint, purpose } => {
                // text-input-v3 hidden_text / sensitive_data hints and password / PIN purposes.
                client.sensitive =
                    u32::from(hint) & 0xc0 != 0 || matches!(u32::from(purpose), 8 | 9);
            }
            im::Event::Done => client.done(handle),
            im::Event::Unavailable => {
                client.failure = Some("COSMIC did not grant the input-method slot; check for another running input method".into());
            }
            _ => {}
        }
    }
}

impl Dispatch<grab::ZwpInputMethodKeyboardGrabV2, ()> for Client {
    fn event(
        client: &mut Self,
        object: &grab::ZwpInputMethodKeyboardGrabV2,
        event: grab::Event,
        _: &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        if client.grab.as_ref() != Some(object) {
            return;
        }
        match event {
            grab::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let file = std::fs::File::from(fd);
                match keyboard::Keymap::from_file(&file, size) {
                    Ok(keymap) => {
                        client.virtual_keyboard.keymap(1, file.as_fd(), size);
                        client.keyboard = Some(keymap);
                    }
                    Err(error) => client.failure = Some(error),
                }
            }
            grab::Event::Keymap { .. } => {
                client.failure = Some("unsupported compositor keymap".into())
            }
            grab::Event::Key {
                time,
                key,
                state: WEnum::Value(state),
                ..
            } => client.key(time, key, state, handle),
            grab::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(keyboard) = &mut client.keyboard {
                    keyboard.modifiers(mods_depressed, mods_latched, mods_locked, group);
                    client.virtual_keyboard.modifiers(
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                    );
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(Client: ignore wl_seat::WlSeat);
delegate_noop!(Client: ignore wl_compositor::WlCompositor);
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore manager::ZwpInputMethodManagerV2);
delegate_noop!(Client: ignore virtual_manager::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Client: ignore virtual_keyboard::ZwpVirtualKeyboardV1);
delegate_noop!(Client: ignore zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2);
