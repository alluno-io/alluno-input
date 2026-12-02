//! libxkbcommon, loaded at run time for a virtual keyboard: the keymap it is given and the
//! modifier state its keys build, which the wlroots protocol leaves to the client.

use std::ffi::{CStr, CString, c_char, c_int, c_void};

use alluno_input_core::{Error, Result};

const LIBRARY: &CStr = c"libxkbcommon.so.0";
const FORMAT_TEXT_V1: c_int = 1;
const KEY_UP: c_int = 0;
const KEY_DOWN: c_int = 1;
const MODS_DEPRESSED: c_int = 1 << 0;
const MODS_LATCHED: c_int = 1 << 1;
const MODS_LOCKED: c_int = 1 << 2;
const LAYOUT_EFFECTIVE: c_int = 1 << 7;
/// What xkb adds to an evdev code to make its keycode.
const EVDEV_OFFSET: u32 = 8;

/// The modifier state a keyboard reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mods {
    /// Modifiers held down.
    pub depressed: u32,
    /// Modifiers latched for the next key.
    pub latched: u32,
    /// Modifiers locked on.
    pub locked: u32,
    /// The layout in effect.
    pub group: u32,
}

type ContextNew = unsafe extern "C" fn(c_int) -> *mut c_void;
type KeymapFromNames = unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> *mut c_void;
type KeymapFromString =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int, c_int) -> *mut c_void;
type KeymapAsString = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_char;
type StateNew = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type UpdateKey = unsafe extern "C" fn(*mut c_void, u32, c_int) -> c_int;
type Serialize = unsafe extern "C" fn(*mut c_void, c_int) -> u32;
type Unref = unsafe extern "C" fn(*mut c_void);

/// A keymap and the state of its modifiers.
pub(crate) struct Xkb {
    library: *mut c_void,
    context: *mut c_void,
    keymap: *mut c_void,
    state: *mut c_void,
    update_key: UpdateKey,
    serialize_mods: Serialize,
    serialize_layout: Serialize,
    state_unref: Unref,
    keymap_unref: Unref,
    context_unref: Unref,
    last: Option<Mods>,
}

fn symbol<T: Copy>(library: *mut c_void, name: &CStr) -> Result<T> {
    // SAFETY: `library` is a live dlopen handle and `name` is NUL-terminated.
    let pointer = unsafe { libc::dlsym(library, name.as_ptr()) };
    if pointer.is_null() {
        return Err(Error::unavailable(format!(
            "libxkbcommon lacks {}",
            name.to_string_lossy()
        )));
    }
    // SAFETY: `T` is the function pointer type the symbol is declared with in xkbcommon.h.
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&pointer) })
}

impl Xkb {
    /// The keymap in `text`, xkb's text format.
    pub(crate) fn from_text(text: &str) -> Result<Self> {
        let text = CString::new(text).map_err(Error::backend)?;
        Self::load(|context, library| {
            let from_string: KeymapFromString = symbol(library, c"xkb_keymap_new_from_string")?;
            // SAFETY: a live context and a NUL-terminated keymap in the text format.
            Ok(unsafe { from_string(context, text.as_ptr(), FORMAT_TEXT_V1, 0) })
        })
    }

    /// The session's default keymap (xkb's rules, model and layout from the environment), with
    /// its text for the compositor.
    pub(crate) fn default_keymap() -> Result<(Self, String)> {
        let xkb = Self::load(|context, library| {
            let from_names: KeymapFromNames = symbol(library, c"xkb_keymap_new_from_names")?;
            // SAFETY: a live context; no names means xkb's environment defaults.
            Ok(unsafe { from_names(context, std::ptr::null(), 0) })
        })?;
        let as_string: KeymapAsString = symbol(xkb.library, c"xkb_keymap_get_as_string")?;
        // SAFETY: a live keymap; the returned string is malloc'd and freed below.
        let raw = unsafe { as_string(xkb.keymap, FORMAT_TEXT_V1) };
        if raw.is_null() {
            return Err(Error::backend("xkb could not write the keymap"));
        }
        // SAFETY: xkb returned a NUL-terminated string it allocated with malloc.
        let text = unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: freeing the string xkb allocated, once.
        unsafe { libc::free(raw.cast()) };
        Ok((xkb, text))
    }

    fn load(
        make_keymap: impl FnOnce(*mut c_void, *mut c_void) -> Result<*mut c_void>,
    ) -> Result<Self> {
        // SAFETY: dlopen with a NUL-terminated library name.
        let library = unsafe { libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if library.is_null() {
            return Err(Error::unavailable("libxkbcommon is not installed"));
        }
        let loaded = (|| {
            let context_new: ContextNew = symbol(library, c"xkb_context_new")?;
            let state_new: StateNew = symbol(library, c"xkb_state_new")?;
            let context_unref: Unref = symbol(library, c"xkb_context_unref")?;
            let keymap_unref: Unref = symbol(library, c"xkb_keymap_unref")?;
            // SAFETY: no flags.
            let context = unsafe { context_new(0) };
            if context.is_null() {
                return Err(Error::backend("xkb gave no context"));
            }
            let keymap = match make_keymap(context, library) {
                Ok(keymap) if !keymap.is_null() => keymap,
                other => {
                    // SAFETY: the context made above, released once.
                    unsafe { context_unref(context) };
                    return Err(other
                        .err()
                        .unwrap_or_else(|| Error::backend("xkb refused the keymap")));
                }
            };
            // SAFETY: a live keymap.
            let state = unsafe { state_new(keymap) };
            if state.is_null() {
                // SAFETY: the keymap and context made above, released once each.
                unsafe {
                    keymap_unref(keymap);
                    context_unref(context);
                }
                return Err(Error::backend("xkb gave no state"));
            }
            Ok(Self {
                library,
                context,
                keymap,
                state,
                update_key: symbol(library, c"xkb_state_update_key")?,
                serialize_mods: symbol(library, c"xkb_state_serialize_mods")?,
                serialize_layout: symbol(library, c"xkb_state_serialize_layout")?,
                state_unref: symbol(library, c"xkb_state_unref")?,
                keymap_unref,
                context_unref,
                last: None,
            })
        })();
        if loaded.is_err() {
            // SAFETY: the handle opened above, closed once on failure.
            unsafe { libc::dlclose(library) };
        }
        loaded
    }

    /// Applies the evdev key `code` going down or up; the new modifier state when it changed.
    pub(crate) fn update(&mut self, code: u16, pressed: bool) -> Option<Mods> {
        let direction = if pressed { KEY_DOWN } else { KEY_UP };
        // SAFETY: a live state; any keycode is accepted.
        unsafe { (self.update_key)(self.state, u32::from(code) + EVDEV_OFFSET, direction) };
        // SAFETY: a live state, serialized one component at a time.
        let mods = unsafe {
            Mods {
                depressed: (self.serialize_mods)(self.state, MODS_DEPRESSED),
                latched: (self.serialize_mods)(self.state, MODS_LATCHED),
                locked: (self.serialize_mods)(self.state, MODS_LOCKED),
                group: (self.serialize_layout)(self.state, LAYOUT_EFFECTIVE),
            }
        };
        if self.last == Some(mods) {
            return None;
        }
        self.last = Some(mods);
        Some(mods)
    }
}

impl Drop for Xkb {
    fn drop(&mut self) {
        // SAFETY: each object made in `load`, released once, then the library closed.
        unsafe {
            (self.state_unref)(self.state);
            (self.keymap_unref)(self.keymap);
            (self.context_unref)(self.context);
            libc::dlclose(self.library);
        }
    }
}
