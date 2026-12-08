use std::fs::File;
use std::os::unix::fs::FileExt;
use std::ptr::NonNull;

use xkbcommon_dl as xkb;

use super::{Result, CONTROL_MASK, MOD1_MASK, SUPER_MASK};

pub(super) struct Keymap {
    library: &'static xkb::XkbCommon,
    state: NonNull<xkb::xkb_state>,
}

impl Keymap {
    pub(super) fn from_file(file: &File, size: u32) -> Result<Self> {
        if !(1..=4 * 1024 * 1024).contains(&size) {
            return Err("invalid compositor keymap size".into());
        }
        let mut bytes = vec![0; size as usize];
        file.read_exact_at(&mut bytes, 0)?;
        let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
        let library = xkb::xkbcommon_option().ok_or("libxkbcommon is unavailable")?;

        // libxkbcommon owns independent references for the state and keymap.
        unsafe {
            let context = (library.xkb_context_new)(xkb::xkb_context_flags::XKB_CONTEXT_NO_FLAGS);
            let context = NonNull::new(context).ok_or("cannot create XKB context")?;
            let keymap = (library.xkb_keymap_new_from_buffer)(
                context.as_ptr(),
                bytes.as_ptr().cast(),
                bytes.len(),
                xkb::xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb::xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            );
            (library.xkb_context_unref)(context.as_ptr());
            let keymap = NonNull::new(keymap).ok_or("cannot parse compositor keymap")?;
            let state = (library.xkb_state_new)(keymap.as_ptr());
            (library.xkb_keymap_unref)(keymap.as_ptr());
            let state = NonNull::new(state).ok_or("cannot create XKB state")?;
            Ok(Self { library, state })
        }
    }

    pub(super) fn modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        unsafe {
            (self.library.xkb_state_update_mask)(
                self.state.as_ptr(),
                depressed,
                latched,
                locked,
                0,
                0,
                group,
            );
        }
    }

    pub(super) fn translate(&self, evdev: u32) -> (u32, u32) {
        let symbol =
            unsafe { (self.library.xkb_state_key_get_one_sym)(self.state.as_ptr(), evdev + 8) };
        let mut mask = 0;
        for (name, bit) in [
            (xkb::XKB_MOD_NAME_CTRL, CONTROL_MASK),
            (xkb::XKB_MOD_NAME_ALT, MOD1_MASK),
            (xkb::XKB_MOD_NAME_LOGO, SUPER_MASK),
        ] {
            let active = unsafe {
                (self.library.xkb_state_mod_name_is_active)(
                    self.state.as_ptr(),
                    name.as_ptr().cast(),
                    xkb::xkb_state_component::XKB_STATE_MODS_EFFECTIVE,
                )
            };
            if active > 0 {
                mask |= bit;
            }
        }
        (symbol, mask)
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        unsafe { (self.library.xkb_state_unref)(self.state.as_ptr()) }
    }
}
