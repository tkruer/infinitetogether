//! Keeps mouse/keyboard input away from the game while the overlay is open.
//!
//! The game reads both through DirectInput 8 (window messages alone are not enough: moving the
//! mouse over the overlay turned the camera, verified 2026-12-11). Our proxy owns
//! DirectInput8Create, so we hook IDirectInput8::CreateDevice to learn the system mouse and
//! keyboard devices, then hook IDirectInputDevice8::GetDeviceState/GetDeviceData and return empty
//! input for those two devices while overlay::is_visible(). Data is still read (and discarded),
//! so nothing piles up and the camera does not jump when the overlay closes.

use std::ffi::c_void;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use windows::core::GUID;

use super::overlay;
use crate::core::{guarded, hooks};

// dinput.h GUIDs, defined here to avoid linking dxguid.lib.
const SYS_MOUSE: GUID = GUID::from_values(
    0x6F1D2B60,
    0xD5A0,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);
const SYS_KEYBOARD: GUID = GUID::from_values(
    0x6F1D2B61,
    0xD5A0,
    0x11CF,
    [0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00],
);

// COM vtable slots (dinput.h): IDirectInput8 = IUnknown(3) + CreateDevice(3).
// IDirectInputDevice8: IUnknown(3), GetCapabilities, EnumObjects, GetProperty, SetProperty,
// Acquire, Unacquire, GetDeviceState(9), GetDeviceData(10).
const CREATE_DEVICE: usize = 3;
const GET_DEVICE_STATE: usize = 9;
const GET_DEVICE_DATA: usize = 10;

type CreateDeviceFn = unsafe extern "system-unwind" fn(
    this: *mut c_void,
    guid: *const GUID,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32;
type GetStateFn =
    unsafe extern "system-unwind" fn(this: *mut c_void, size: u32, data: *mut c_void) -> i32;
type GetDataFn = unsafe extern "system-unwind" fn(
    this: *mut c_void,
    obj_size: u32,
    data: *mut c_void,
    inout: *mut u32,
    flags: u32,
) -> i32;

static CREATE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static GET_STATE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static GET_DATA: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// The game creates more than one mouse device (seen: two, 2026-12-11), so keep them all.
const MAX_DEVICES: usize = 8;
static DEVICES: [AtomicPtr<c_void>; MAX_DEVICES] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; MAX_DEVICES];
static LOGGED_BLOCK: AtomicBool = AtomicBool::new(false);
static LOGGED_STATE: AtomicBool = AtomicBool::new(false);
static LOGGED_DATA: AtomicBool = AtomicBool::new(false);
static CREATE_ONCE: Once = Once::new();
static DEVICE_ONCE: Once = Once::new();

fn track(dev: *mut c_void) {
    for slot in &DEVICES {
        if slot.load(Ordering::Acquire) == dev
            || slot
                .compare_exchange(
                    std::ptr::null_mut(),
                    dev,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            return;
        }
    }
    log_warn!(
        "Input: more than {MAX_DEVICES} mouse/keyboard devices; {:08X} not blocked",
        dev as usize
    );
}

/// # Safety
/// `com` must point to a live COM object whose vtable has more than `index` entries.
unsafe fn vtable_slot(com: *mut c_void, index: usize) -> *mut c_void {
    // SAFETY: guaranteed by the caller.
    unsafe { *(*(com as *const *const *mut c_void)).add(index) }
}

fn blocked(dev: *mut c_void) -> bool {
    if dev.is_null() || !overlay::is_visible() {
        return false;
    }
    if DEVICES
        .iter()
        .any(|slot| slot.load(Ordering::Acquire) == dev)
    {
        if !LOGGED_BLOCK.swap(true, Ordering::Relaxed) {
            log_info!(
                "Input: blocking game input on {:08X} (overlay open)",
                dev as usize
            );
        }
        return true;
    }
    false
}

unsafe extern "system-unwind" fn hk_get_device_state(
    this: *mut c_void,
    size: u32,
    data: *mut c_void,
) -> i32 {
    // SAFETY: the trampoline was stored before the hook was enabled.
    let original = unsafe {
        std::mem::transmute::<*mut c_void, GetStateFn>(GET_STATE.load(Ordering::Acquire))
    };
    // SAFETY: the game's own call, forwarded unchanged.
    let hr = unsafe { original(this, size, data) };
    let block = guarded(false, || {
        if !LOGGED_STATE.swap(true, Ordering::Relaxed) {
            log_info!("Input: game reads DirectInput via GetDeviceState");
        }
        hr >= 0 && !data.is_null() && blocked(this)
    });
    if block {
        // SAFETY: DirectInput just filled `size` bytes at `data`.
        unsafe { std::ptr::write_bytes(data.cast::<u8>(), 0, size as usize) };
    }
    hr
}

unsafe extern "system-unwind" fn hk_get_device_data(
    this: *mut c_void,
    obj_size: u32,
    data: *mut c_void,
    inout: *mut u32,
    flags: u32,
) -> i32 {
    // SAFETY: the trampoline was stored before the hook was enabled.
    let original =
        unsafe { std::mem::transmute::<*mut c_void, GetDataFn>(GET_DATA.load(Ordering::Acquire)) };
    // SAFETY: the game's own call, forwarded unchanged.
    let hr = unsafe { original(this, obj_size, data, inout, flags) };
    let block = guarded(false, || {
        if !LOGGED_DATA.swap(true, Ordering::Relaxed) {
            log_info!("Input: game reads DirectInput via GetDeviceData");
        }
        hr >= 0 && !inout.is_null() && blocked(this)
    });
    if block {
        // SAFETY: the game's in/out count; the events were read and are discarded.
        unsafe { *inout = 0 };
    }
    hr
}

fn hook_device(dev: *mut c_void) {
    DEVICE_ONCE.call_once(|| {
        // All system devices share dinput8's implementation, so hooking the functions once
        // covers the mouse and the keyboard; blocked() picks the devices.
        let get_state = hk_get_device_state as GetStateFn;
        let get_data = hk_get_device_data as GetDataFn;
        // SAFETY: vtable entries of a live IDirectInputDevice8W and detours with the same
        // signatures.
        unsafe {
            hooks::install(
                vtable_slot(dev, GET_DEVICE_STATE),
                get_state as *mut c_void,
                &GET_STATE,
                "IDirectInputDevice8::GetDeviceState",
            );
            hooks::install(
                vtable_slot(dev, GET_DEVICE_DATA),
                get_data as *mut c_void,
                &GET_DATA,
                "IDirectInputDevice8::GetDeviceData",
            );
        }
    });
}

unsafe extern "system-unwind" fn hk_create_device(
    this: *mut c_void,
    guid: *const GUID,
    out: *mut *mut c_void,
    outer: *mut c_void,
) -> i32 {
    // SAFETY: the trampoline was stored before the hook was enabled.
    let original = unsafe {
        std::mem::transmute::<*mut c_void, CreateDeviceFn>(CREATE.load(Ordering::Acquire))
    };
    // SAFETY: the game's own call, forwarded unchanged.
    let hr = unsafe { original(this, guid, out, outer) };
    guarded((), || {
        // SAFETY: on success DirectInput wrote a device pointer to `out`; `guid` is the
        // caller's REFGUID.
        let (dev, guid) = unsafe {
            if hr < 0 || out.is_null() || (*out).is_null() || guid.is_null() {
                return;
            }
            (*out, *guid)
        };
        if guid == SYS_MOUSE {
            log_info!("Input: system mouse device {:08X}", dev as usize);
        } else if guid == SYS_KEYBOARD {
            log_info!("Input: system keyboard device {:08X}", dev as usize);
        } else {
            return; // gamepads etc. are left alone
        }
        track(dev);
        hook_device(dev);
    });
    hr
}

/// Called by the proxy right after the real DirectInput8Create succeeded. Fail-soft.
pub fn on_direct_input_created(dinput: *mut c_void) {
    if dinput.is_null() {
        return;
    }
    CREATE_ONCE.call_once(|| {
        if !hooks::init() {
            return;
        }
        let detour = hk_create_device as CreateDeviceFn;
        // SAFETY: the vtable entry of a live IDirectInput8W and a detour with its signature.
        let ok = unsafe {
            hooks::install(
                vtable_slot(dinput, CREATE_DEVICE),
                detour as *mut c_void,
                &CREATE,
                "IDirectInput8::CreateDevice",
            )
        };
        if !ok {
            log_warn!("Input: overlay cannot block game mouse/keyboard (CreateDevice hook failed)");
        }
    });
}
