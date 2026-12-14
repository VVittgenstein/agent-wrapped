use crate::render::RenderedCard;
use rayon::prelude::*;
use std::cell::Cell;
use std::ffi::c_void;
use std::io::{Cursor, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Command, ExitCode, Stdio};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, HANDLE, HGLOBAL, HWND, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, ReleaseMutex, ResetEvent, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage,
    HWND_MESSAGE, MSG, PM_REMOVE, QS_ALLINPUT,
};

const CF_DIB: u32 = 8;
const BI_RGB: u32 = 0;
const BITMAPINFOHEADER_SIZE: usize = 40;
const PELS_PER_METER_96_DPI: i32 = 3780;

const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
const CLIPBOARD_MUTEX_TIMEOUT_MS: u32 = 4000;
const HISTORY_CHANGED_WAIT_MS: u32 = 1500;
const HISTORY_MIN_SIGNAL_MS: u64 = 60;
const HISTORY_FALLBACK_SLEEP_MS: u64 = 450;
const MAX_IPC_CARDS: u32 = 8;
const MAX_IPC_SINGLE_PNG_BYTES: usize = 32 * 1024 * 1024;

const RO_INIT_SINGLETHREADED: i32 = 0;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const S_OK: i32 = 0;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// 00000000-0000-0000-c000-000000000046
const IID_IUNKNOWN: Guid = Guid {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

// 94ea2b94-e9cc-49e0-c0ff-ee64ca8f5b90
const IID_IAGILE_OBJECT: Guid = Guid {
    data1: 0x94ea_2b94,
    data2: 0xe9cc,
    data3: 0x49e0,
    data4: [0xc0, 0xff, 0xee, 0x64, 0xca, 0x8f, 0x5b, 0x90],
};

// d2ac1b6a-d29f-554b-b303-f0452345fe02
const IID_ICLIPBOARD_STATICS2: Guid = Guid {
    data1: 0xd2ac_1b6a,
    data2: 0xd29f,
    data3: 0x554b,
    data4: [0xb3, 0x03, 0xf0, 0x45, 0x23, 0x45, 0xfe, 0x02],
};

// df4aac23-4002-5d4c-a237-2526e344978d
const IID_IEVENT_HANDLER_HISTORY_CHANGED: Guid = Guid {
    data1: 0xdf4a_ac23,
    data2: 0x4002,
    data3: 0x5d4c,
    data4: [0xa2, 0x37, 0x25, 0x26, 0xe3, 0x44, 0x97, 0x8d],
};

#[repr(C)]
struct HstringHeader {
    reserved: [*mut c_void; 3],
}

#[link(name = "combase", kind = "raw-dylib")]
extern "system" {
    fn RoInitialize(init_type: i32) -> i32;
    fn RoUninitialize();
    fn WindowsCreateStringReference(
        source_string: *const u16,
        length: u32,
        hstring_header: *mut HstringHeader,
        string: *mut *mut c_void,
    ) -> i32;
    fn RoGetActivationFactory(
        activatable_class_id: *mut c_void,
        iid: *const Guid,
        factory: *mut *mut c_void,
    ) -> i32;
}

#[repr(C)]
struct IClipboardStatics2 {
    lp_vtbl: *const IClipboardStatics2Vtbl,
}

#[repr(C)]
struct IClipboardStatics2Vtbl {
    query_interface:
        unsafe extern "system" fn(this: *mut c_void, riid: *const Guid, ppv: *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    _inspectable_and_methods_3_to_9: [*const c_void; 7],
    is_history_enabled: unsafe extern "system" fn(this: *mut c_void, result: *mut u8) -> i32,
    _methods_11_to_12: [*const c_void; 2],
    add_history_changed:
        unsafe extern "system" fn(this: *mut c_void, handler: *mut c_void, token: *mut i64) -> i32,
    remove_history_changed: unsafe extern "system" fn(this: *mut c_void, token: i64) -> i32,
    _methods_15_to_18: [*const c_void; 4],
}

#[repr(C)]
struct EventHandlerVtbl {
    query_interface:
        unsafe extern "system" fn(this: *mut c_void, riid: *const Guid, ppv: *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    invoke: unsafe extern "system" fn(
        this: *mut c_void,
        sender: *mut c_void,
        args: *mut c_void,
    ) -> i32,
}

struct SharedEventHandle(HANDLE);
unsafe impl Send for SharedEventHandle {}
unsafe impl Sync for SharedEventHandle {}

impl Drop for SharedEventHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[repr(C)]
struct HistoryChangedHandler {
    lp_vtbl: *const EventHandlerVtbl,
    ref_count: AtomicU32,
    event: Arc<SharedEventHandle>,
}

static HISTORY_HANDLER_VTBL: EventHandlerVtbl = EventHandlerVtbl {
    query_interface: handler_query_interface,
    add_ref: handler_add_ref,
    release: handler_release,
    invoke: handler_invoke,
};

unsafe extern "system" fn handler_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    if this.is_null() || riid.is_null() {
        *ppv = ptr::null_mut();
        return E_POINTER;
    }
    let wanted = *riid;
    if wanted == IID_IUNKNOWN
        || wanted == IID_IAGILE_OBJECT
        || wanted == IID_IEVENT_HANDLER_HISTORY_CHANGED
    {
        let obj = &*(this as *const HistoryChangedHandler);
        obj.ref_count.fetch_add(1, Ordering::Relaxed);
        *ppv = this;
        S_OK
    } else {
        *ppv = ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn handler_add_ref(this: *mut c_void) -> u32 {
    let obj = &*(this as *const HistoryChangedHandler);
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn handler_release(this: *mut c_void) -> u32 {
    let obj = &*(this as *const HistoryChangedHandler);
    let prev = obj.ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        drop(Box::from_raw(this as *mut HistoryChangedHandler));
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn handler_invoke(
    this: *mut c_void,
    _sender: *mut c_void,
    _args: *mut c_void,
) -> i32 {
    if !this.is_null() {
        let obj = &*(this as *const HistoryChangedHandler);
        let _ = SetEvent(obj.event.0);
    }
    S_OK
}

impl HistoryChangedHandler {
    fn new_raw(event: Arc<SharedEventHandle>) -> *mut HistoryChangedHandler {
        Box::into_raw(Box::new(Self {
            lp_vtbl: &HISTORY_HANDLER_VTBL,
            ref_count: AtomicU32::new(1),
            event,
        }))
    }
}

struct WinRtHistoryWatcher {
    need_ro_uninit: bool,
    statics2: *mut IClipboardStatics2,
    token: Option<i64>,
    event: Arc<SharedEventHandle>,
}

impl WinRtHistoryWatcher {
    fn subscribe() -> Option<Self> {
        Self::subscribe_diag().ok()
    }

    fn subscribe_diag() -> Result<Self, String> {
        unsafe {
            let h_evt = CreateEventW(ptr::null(), 0, 0, ptr::null());
            if h_evt.is_null() {
                return Err("CreateEventW null".to_string());
            }
            let event = Arc::new(SharedEventHandle(h_evt));

            // Windows.ApplicationModel.DataTransfer.Clipboard has ThreadingType=SINGLE (STA);
            // calling RoGetActivationFactory from MTA returns RO_E_UNSUPPORTED_FROM_MTA (0x8000001d).
            let hr_init = RoInitialize(RO_INIT_SINGLETHREADED);
            let need_ro_uninit = hr_init >= 0;
            if hr_init < 0 {
                return Err(format!("RoInitialize(STA) failed: 0x{:08x}", hr_init as u32));
            }

            let class_utf16: Vec<u16> = "Windows.ApplicationModel.DataTransfer.Clipboard"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut hstr_hdr = HstringHeader {
                reserved: [ptr::null_mut(); 3],
            };
            let mut hstr: *mut c_void = ptr::null_mut();
            let hr_str = WindowsCreateStringReference(
                class_utf16.as_ptr(),
                (class_utf16.len() - 1) as u32,
                &mut hstr_hdr,
                &mut hstr,
            );
            if hr_str < 0 || hstr.is_null() {
                if need_ro_uninit {
                    RoUninitialize();
                }
                return Err(format!("WindowsCreateStringReference failed: 0x{:08x}", hr_str as u32));
            }

            let mut factory_ptr: *mut c_void = ptr::null_mut();
            let hr_fac =
                RoGetActivationFactory(hstr, &IID_ICLIPBOARD_STATICS2, &mut factory_ptr);
            if hr_fac < 0 || factory_ptr.is_null() {
                if need_ro_uninit {
                    RoUninitialize();
                }
                return Err(format!("RoGetActivationFactory failed: 0x{:08x}", hr_fac as u32));
            }

            let statics2 = factory_ptr as *mut IClipboardStatics2;
            let vtbl = &*(*statics2).lp_vtbl;

            let handler_raw = HistoryChangedHandler::new_raw(Arc::clone(&event));
            let mut token: i64 = 0;
            let hr_add =
                (vtbl.add_history_changed)(statics2 as *mut c_void, handler_raw as *mut c_void, &mut token);
            // Drop our initial local reference; `statics2` now holds its own COM reference if `hr_add >= 0`.
            let _ = handler_release(handler_raw as *mut c_void);

            if hr_add < 0 {
                let _ = (vtbl.release)(statics2 as *mut c_void);
                if need_ro_uninit {
                    RoUninitialize();
                }
                return Err(format!("add_HistoryChanged failed: 0x{:08x}", hr_add as u32));
            }

            Ok(Self {
                need_ro_uninit,
                statics2,
                token: Some(token),
                event,
            })
        }
    }

    fn reset(&self) {
        unsafe {
            let _ = ResetEvent(self.event.0);
        }
    }

    fn wait(&self, timeout_ms: u32) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        unsafe {
            loop {
                // Fast check if event is already signaled
                if WaitForSingleObject(self.event.0, 0) == WAIT_OBJECT_0 {
                    return true;
                }
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let rem_ms = (deadline - now).as_millis().min(u32::MAX as u128) as u32;
                let handles = [self.event.0];
                let res = MsgWaitForMultipleObjects(1, handles.as_ptr(), 0, rem_ms, QS_ALLINPUT);
                if res == WAIT_OBJECT_0 {
                    return true;
                }
                if res == WAIT_OBJECT_0 + 1 {
                    // Pump any STA COM / window messages while waiting
                    let mut msg: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }
                } else {
                    // WAIT_TIMEOUT or error
                    return WaitForSingleObject(self.event.0, 0) == WAIT_OBJECT_0;
                }
            }
        }
    }
}

impl Drop for WinRtHistoryWatcher {
    fn drop(&mut self) {
        unsafe {
            if !self.statics2.is_null() {
                let vtbl = &*(*self.statics2).lp_vtbl;
                if let Some(tok) = self.token.take() {
                    let _ = (vtbl.remove_history_changed)(self.statics2 as *mut c_void, tok);
                }
                let _ = (vtbl.release)(self.statics2 as *mut c_void);
                self.statics2 = ptr::null_mut();
            }
            if self.need_ro_uninit {
                RoUninitialize();
            }
        }
    }
}

#[inline]
fn eval_clipboard_history_policy(allow_policy: Option<u32>, user_enabled: Option<u32>) -> bool {
    if allow_policy == Some(0) {
        return false;
    }
    user_enabled == Some(1)
}

fn read_reg_dword(hkey: HKEY, subkey: &str, value_name: &str) -> Option<u32> {
    let sub_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Vec<u16> = value_name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            hkey,
            sub_w.as_ptr(),
            val_w.as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            &mut data as *mut u32 as *mut c_void,
            &mut size,
        )
    };
    if status == 0 {
        Some(data)
    } else {
        None
    }
}

/// Fast registry check (<0.05 ms) for whether Windows `Win+V` Clipboard History is enabled.
pub fn is_clipboard_history_enabled() -> bool {
    let allow_policy = read_reg_dword(
        HKEY_LOCAL_MACHINE,
        "SOFTWARE\\Policies\\Microsoft\\Windows\\System",
        "AllowClipboardHistory",
    );
    let user_enabled = read_reg_dword(
        HKEY_CURRENT_USER,
        "Software\\Microsoft\\Clipboard",
        "EnableClipboardHistory",
    );
    eval_clipboard_history_policy(allow_policy, user_enabled)
}

thread_local! {
    static TL_OWNER_HWND: Cell<isize> = const { Cell::new(0) };
}

unsafe fn thread_clipboard_owner_hwnd() -> HWND {
    TL_OWNER_HWND.with(|cell| {
        let cur = cell.get();
        if cur != 0 {
            return cur as HWND;
        }
        // Built-in Win32 "STATIC" class under HWND_MESSAGE needs zero RegisterClassW boilerplate
        // and creates zero visible UI while giving deterministic clipboard ownership.
        let cls: [u16; 7] = [
            b'S' as u16,
            b'T' as u16,
            b'A' as u16,
            b'T' as u16,
            b'I' as u16,
            b'C' as u16,
            0,
        ];
        let empty: [u16; 1] = [0];
        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            empty.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
        );
        if !hwnd.is_null() {
            cell.set(hwnd as isize);
        }
        hwnd
    })
}

/// Stepped `OpenClipboard` retry up to 255 ms (`15 * 2 ms + 45 * 5 ms`).
unsafe fn open_clipboard_stepped(owner_hwnd: HWND) -> bool {
    let mut hwnd = owner_hwnd;
    for attempt in 0..61 {
        if OpenClipboard(hwnd) != 0 {
            return true;
        }
        // ERROR_INVALID_WINDOW_HANDLE (1400): fall back to null owner immediately
        if !hwnd.is_null() && GetLastError() == 1400 {
            hwnd = ptr::null_mut();
            if OpenClipboard(hwnd) != 0 {
                return true;
            }
        }
        if attempt < 15 {
            thread::sleep(Duration::from_millis(2));
        } else if attempt < 60 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    false
}

struct PreparedClipboardHandles {
    h_dib: HGLOBAL,
    h_png: Option<HGLOBAL>,
    h_hist: Option<HGLOBAL>,
}

impl PreparedClipboardHandles {
    fn from_png_and_rgba(
        png_bytes: &[u8],
        rgba_bytes: &[u8],
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("Invalid image dimensions (0x0)".to_string());
        }
        let row_bytes = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| "Image width overflow".to_string())?;
        let pixel_bytes = row_bytes
            .checked_mul(height as usize)
            .ok_or_else(|| "Image pixel buffer size overflow".to_string())?;
        if rgba_bytes.len() != pixel_bytes {
            return Err(format!(
                "RGBA buffer length mismatch: expected {}, got {}",
                pixel_bytes,
                rgba_bytes.len()
            ));
        }
        let dib_total_bytes = BITMAPINFOHEADER_SIZE
            .checked_add(pixel_bytes)
            .ok_or_else(|| "DIB allocation size overflow".to_string())?;

        let h_dib =
            unsafe { alloc_dib_from_rgba(rgba_bytes, width, height, row_bytes, dib_total_bytes)? };
        let h_png = if !png_bytes.is_empty() {
            unsafe { alloc_global_bytes(png_bytes).ok() }
        } else {
            None
        };
        let h_hist = unsafe { alloc_global_bytes(&1u32.to_le_bytes()).ok() };

        Ok(Self {
            h_dib,
            h_png,
            h_hist,
        })
    }

    unsafe fn free_all(mut self) {
        if !self.h_dib.is_null() {
            let _ = GlobalFree(self.h_dib);
            self.h_dib = ptr::null_mut();
        }
        if let Some(hp) = self.h_png.take() {
            let _ = GlobalFree(hp);
        }
        if let Some(hh) = self.h_hist.take() {
            let _ = GlobalFree(hh);
        }
    }

    fn publish(mut self) -> Result<u32, String> {
        unsafe {
            let owner = thread_clipboard_owner_hwnd();
            if !open_clipboard_stepped(owner) {
                let err = GetLastError();
                self.free_all();
                return Err(format!("OpenClipboard failed (Win32 error {})", err));
            }

            if EmptyClipboard() == 0 {
                let err = GetLastError();
                let _ = CloseClipboard();
                self.free_all();
                return Err(format!("EmptyClipboard failed (Win32 error {})", err));
            }

            // 1. CF_DIB (32-bit bottom-up BGRA BITMAPINFOHEADER); Windows synthesizes CF_BITMAP / CF_DIBV5.
            let dib_res = SetClipboardData(CF_DIB, self.h_dib as HANDLE);
            if dib_res.is_null() {
                let err = GetLastError();
                let _ = CloseClipboard();
                self.free_all();
                return Err(format!(
                    "SetClipboardData(CF_DIB) failed (Win32 error {})",
                    err
                ));
            }
            // Ownership of `h_dib` now belongs to the OS clipboard.
            self.h_dib = ptr::null_mut();

            // 2. Registered "PNG" format for browsers and modern apps.
            if let Some(hp) = self.h_png.take() {
                let png_fmt_name: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
                let cf_png = RegisterClipboardFormatW(png_fmt_name.as_ptr());
                if cf_png == 0 || SetClipboardData(cf_png, hp as HANDLE).is_null() {
                    let _ = GlobalFree(hp);
                }
            }

            // 3. Registered "CanIncludeInClipboardHistory" = DWORD(1) for Win+V ingestion.
            if let Some(hh) = self.h_hist.take() {
                let hist_fmt: Vec<u16> = "CanIncludeInClipboardHistory"
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let cf_hist = RegisterClipboardFormatW(hist_fmt.as_ptr());
                if cf_hist == 0 || SetClipboardData(cf_hist, hh as HANDLE).is_null() {
                    let _ = GlobalFree(hh);
                }
            }

            let _ = CloseClipboard();
            Ok(GetClipboardSequenceNumber())
        }
    }
}

pub fn copy_png_and_rgba_to_clipboard(
    png_bytes: &[u8],
    rgba_bytes: &[u8],
    width: u32,
    height: u32,
) -> Result<(), String> {
    let prepared = PreparedClipboardHandles::from_png_and_rgba(png_bytes, rgba_bytes, width, height)?;
    prepared.publish().map(|_| ())
}

struct NamedMutexGuard(HANDLE);

impl NamedMutexGuard {
    fn acquire_default() -> Option<Self> {
        let name: Vec<u16> = "Local\\AgentWrappedClipboardPushMutex"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        Self::acquire_utf16(&name, CLIPBOARD_MUTEX_TIMEOUT_MS)
    }

    fn acquire_utf16(null_terminated_name: &[u16], timeout_ms: u32) -> Option<Self> {
        unsafe {
            let h = CreateMutexW(ptr::null(), 0, null_terminated_name.as_ptr());
            if h.is_null() {
                return None;
            }
            let wait = WaitForSingleObject(h, timeout_ms);
            if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                Some(Self(h))
            } else {
                let _ = CloseHandle(h);
                None
            }
        }
    }
}

impl Drop for NamedMutexGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn wait_for_history_commit(watcher: Option<&WinRtHistoryWatcher>, since_publish: Instant) {
    if let Some(w) = watcher {
        let budget = Duration::from_millis(HISTORY_CHANGED_WAIT_MS as u64);
        loop {
            let elapsed = since_publish.elapsed();
            if elapsed >= budget {
                break;
            }
            let rem_ms = (budget - elapsed).as_millis().min(u32::MAX as u128) as u32;
            let signaled = w.wait(rem_ms);
            if !signaled {
                break;
            }
            // Guard against any pre-existing cbdhsvc HistoryChanged event that was already
            // in flight before `since_publish` (<60 ms is faster than 8.4 MiB DIB ingestion).
            if since_publish.elapsed() >= Duration::from_millis(HISTORY_MIN_SIGNAL_MS) {
                return;
            }
        }
    }
    let elapsed_ms = since_publish.elapsed().as_millis() as u64;
    if elapsed_ms < HISTORY_FALLBACK_SLEEP_MS {
        thread::sleep(Duration::from_millis(HISTORY_FALLBACK_SLEEP_MS - elapsed_ms));
    }
}

/// Synchronously pushes rendered cards into `Win+V` Clipboard History in order (used by `--sync-clipboard`
/// and as single-card fast path when `cards.len() == 1 || !is_clipboard_history_enabled()`).
pub fn push_rendered_cards_in_process(cards: &[&RenderedCard]) -> Result<usize, String> {
    if cards.is_empty() {
        return Ok(0);
    }
    if cards.len() == 1 || !is_clipboard_history_enabled() {
        let last = cards.last().unwrap();
        copy_png_and_rgba_to_clipboard(&last.png, &last.rgba, last.width, last.height)?;
        return Ok(1);
    }

    let _mutex = NamedMutexGuard::acquire_default()
        .ok_or_else(|| "Timed out waiting for Local\\AgentWrappedClipboardPushMutex".to_string())?;
    let watcher = WinRtHistoryWatcher::subscribe();

    let first = cards[0];
    let mut next_prepared = Some(PreparedClipboardHandles::from_png_and_rgba(
        &first.png,
        &first.rgba,
        first.width,
        first.height,
    )?);

    let mut pushed = 0usize;
    for idx in 0..cards.len() {
        if let Some(ref w) = watcher {
            w.reset();
        }
        let cur = next_prepared.take().unwrap();
        let seq_k = cur.publish()?;
        let pub_t = Instant::now();
        pushed += 1;

        if idx + 1 < cards.len() {
            let nxt = cards[idx + 1];
            let prep_next = PreparedClipboardHandles::from_png_and_rgba(
                &nxt.png,
                &nxt.rgba,
                nxt.width,
                nxt.height,
            )?;
            wait_for_history_commit(watcher.as_ref(), pub_t);

            // Abort remaining pushes if user copied something mid-sequence!
            let cur_seq = unsafe { GetClipboardSequenceNumber() };
            if cur_seq != seq_k {
                unsafe { prep_next.free_all() };
                break;
            }
            next_prepared = Some(prep_next);
        }
    }

    Ok(pushed)
}

fn encode_clipboard_ipc_payload(cards: &[&RenderedCard]) -> Vec<u8> {
    let total_bytes: usize = 4 + cards.iter().map(|c| 4 + c.png.len()).sum::<usize>();
    let mut buf = Vec::with_capacity(total_bytes);
    buf.extend_from_slice(&(cards.len() as u32).to_le_bytes());
    for card in cards {
        buf.extend_from_slice(&(card.png.len() as u32).to_le_bytes());
        buf.extend_from_slice(&card.png);
    }
    buf
}

fn decode_clipboard_ipc_payload(bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if bytes.len() < 4 {
        return Err("Clipboard IPC payload too short".to_string());
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    if count == 0 || count > MAX_IPC_CARDS {
        return Err(format!("Invalid clipboard IPC card count: {}", count));
    }
    let mut pos = 4usize;
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if pos + 4 > bytes.len() {
            return Err("Truncated clipboard IPC length header".to_string());
        }
        let png_len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if png_len == 0 || png_len > MAX_IPC_SINGLE_PNG_BYTES {
            return Err(format!("Invalid clipboard IPC PNG byte length: {}", png_len));
        }
        if pos + png_len > bytes.len() {
            return Err("Truncated clipboard IPC PNG body".to_string());
        }
        out.push(bytes[pos..pos + png_len].to_vec());
        pos += png_len;
    }
    if pos != bytes.len() {
        return Err("Unexpected trailing bytes in clipboard IPC payload".to_string());
    }
    Ok(out)
}

fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let decoder = png::Decoder::new(Cursor::new(png_bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG decode header error: {}", e))?;
    let mut raw = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|e| format!("PNG decode frame error: {}", e))?;
    raw.truncate(info.buffer_size());

    match info.color_type {
        png::ColorType::Rgba => Ok((raw, info.width, info.height)),
        png::ColorType::Rgb => {
            let px_count = (info.width as usize) * (info.height as usize);
            let mut rgba = Vec::with_capacity(px_count * 4);
            for chunk in raw.chunks_exact(3) {
                rgba.push(chunk[0]);
                rgba.push(chunk[1]);
                rgba.push(chunk[2]);
                rgba.push(255);
            }
            Ok((rgba, info.width, info.height))
        }
        other => Err(format!("Unsupported PNG color type: {:?}", other)),
    }
}

/// Spawns `current_exe() --internal-clipboard-push` detached (`CREATE_NO_WINDOW`) via an anonymous stdin RAM pipe,
/// writing `[u32 count][u32 png_len, png_bytes]...` in supplied order and returning immediately.
pub fn spawn_background_clipboard_pusher(cards: &[&RenderedCard]) -> Result<(), String> {
    if cards.is_empty() {
        return Ok(());
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("Failed to resolve current_exe for clipboard pusher: {}", e))?;
    let payload = encode_clipboard_ipc_payload(cards);

    let mut child = Command::new(exe)
        .arg("--internal-clipboard-push")
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to spawn background clipboard pusher: {}", e))?;

    if let Some(mut stdin_pipe) = child.stdin.take() {
        stdin_pipe
            .write_all(&payload)
            .and_then(|_| stdin_pipe.flush())
            .map_err(|e| format!("Failed writing PNG payload to clipboard pusher stdin: {}", e))?;
        // Dropping `stdin_pipe` sends EOF so child finishes reading immediately.
    } else {
        return Err("Background clipboard pusher missing piped stdin".to_string());
    }

    // Do NOT wait on `child`: OS closes parent handle while detached worker completes Win+V ingestion.
    drop(child);
    Ok(())
}

/// Internal entrypoint invoked by `--internal-clipboard-push`.
pub fn run_internal_clipboard_pusher_from_stdin() -> ExitCode {
    let mut raw_stdin = Vec::with_capacity(1024 * 1024);
    if std::io::stdin().lock().read_to_end(&mut raw_stdin).is_err() {
        return ExitCode::from(1);
    }
    let png_list = match decode_clipboard_ipc_payload(&raw_stdin) {
        Ok(list) => list,
        Err(_) => return ExitCode::from(1),
    };

    if png_list.len() == 1 || !is_clipboard_history_enabled() {
        let last_png = png_list.last().unwrap();
        let Ok((rgba, w, h)) = decode_png_to_rgba(last_png) else {
            return ExitCode::from(1);
        };
        return match copy_png_and_rgba_to_clipboard(last_png, &rgba, w, h) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(1),
        };
    }

    let Some(_mutex) = NamedMutexGuard::acquire_default() else {
        return ExitCode::from(1);
    };
    let watcher = WinRtHistoryWatcher::subscribe();

    let Ok((rgba0, w0, h0)) = decode_png_to_rgba(&png_list[0]) else {
        return ExitCode::from(1);
    };
    let Ok(prep0) = PreparedClipboardHandles::from_png_and_rgba(&png_list[0], &rgba0, w0, h0) else {
        return ExitCode::from(1);
    };
    let mut next_prepared = Some(prep0);

    for idx in 0..png_list.len() {
        if let Some(ref w) = watcher {
            w.reset();
        }
        let cur = next_prepared.take().unwrap();
        let Ok(seq_k) = cur.publish() else {
            return ExitCode::from(1);
        };
        let pub_t = Instant::now();

        if idx + 1 < png_list.len() {
            // Overlap decoding Card `idx + 1` into BGRA HGLOBAL while `cbdhsvc` ingests Card `idx`!
            let next_png = &png_list[idx + 1];
            let Ok((rgba_n, wn, hn)) = decode_png_to_rgba(next_png) else {
                return ExitCode::from(1);
            };
            let Ok(prep_next) =
                PreparedClipboardHandles::from_png_and_rgba(next_png, &rgba_n, wn, hn)
            else {
                return ExitCode::from(1);
            };

            wait_for_history_commit(watcher.as_ref(), pub_t);

            // Abort remaining pushes if user copied something mid-sequence!
            let cur_seq = unsafe { GetClipboardSequenceNumber() };
            if cur_seq != seq_k {
                unsafe { prep_next.free_all() };
                break;
            }
            next_prepared = Some(prep_next);
        }
    }

    ExitCode::SUCCESS
}

unsafe fn alloc_global_bytes(data: &[u8]) -> Result<HGLOBAL, String> {
    let hmem = GlobalAlloc(GMEM_MOVEABLE, data.len());
    if hmem.is_null() {
        return Err(format!("GlobalAlloc({}) failed", data.len()));
    }
    let dst = GlobalLock(hmem) as *mut u8;
    if dst.is_null() {
        let _ = GlobalFree(hmem);
        return Err("GlobalLock failed".to_string());
    }
    ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
    let _ = GlobalUnlock(hmem);
    Ok(hmem)
}

unsafe fn alloc_dib_from_rgba(
    rgba_bytes: &[u8],
    width: u32,
    height: u32,
    row_bytes: usize,
    dib_total_bytes: usize,
) -> Result<HGLOBAL, String> {
    let hmem = GlobalAlloc(GMEM_MOVEABLE, dib_total_bytes);
    if hmem.is_null() {
        return Err(format!(
            "GlobalAlloc({}) for CF_DIB failed",
            dib_total_bytes
        ));
    }
    let base: *mut c_void = GlobalLock(hmem);
    if base.is_null() {
        let _ = GlobalFree(hmem);
        return Err("GlobalLock for CF_DIB failed".to_string());
    }

    let out = slice::from_raw_parts_mut(base as *mut u8, dib_total_bytes);
    let hdr = &mut out[..BITMAPINFOHEADER_SIZE];
    hdr[0..4].copy_from_slice(&(BITMAPINFOHEADER_SIZE as u32).to_le_bytes()); // biSize
    hdr[4..8].copy_from_slice(&(width as i32).to_le_bytes()); // biWidth
    hdr[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // biHeight (+height = bottom-up)
    hdr[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
    hdr[14..16].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
    hdr[16..20].copy_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    hdr[20..24].copy_from_slice(&((dib_total_bytes - BITMAPINFOHEADER_SIZE) as u32).to_le_bytes()); // biSizeImage
    hdr[24..28].copy_from_slice(&PELS_PER_METER_96_DPI.to_le_bytes()); // biXPelsPerMeter
    hdr[28..32].copy_from_slice(&PELS_PER_METER_96_DPI.to_le_bytes()); // biYPelsPerMeter
    hdr[32..36].copy_from_slice(&0u32.to_le_bytes()); // biClrUsed
    hdr[36..40].copy_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let dst_pixels = &mut out[BITMAPINFOHEADER_SIZE..];
    let h_usize = height as usize;
    let rows_per_band = (h_usize / 4).max(64);
    let band_bytes = rows_per_band * row_bytes;
    dst_pixels
        .par_chunks_mut(band_bytes)
        .enumerate()
        .for_each(|(band_idx, band_dst)| {
            let start_dst_y = band_idx * rows_per_band;
            for (local_y, dst_row) in band_dst.chunks_exact_mut(row_bytes).enumerate() {
                let dst_y = start_dst_y + local_y;
                let src_y = h_usize - 1 - dst_y;
                let src_row = &rgba_bytes[src_y * row_bytes..(src_y + 1) * row_bytes];
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[2]; // B
                    d[1] = s[1]; // G
                    d[2] = s[0]; // R
                    d[3] = s[3]; // A
                }
            }
        });

    let _ = GlobalUnlock(hmem);
    Ok(hmem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_winrt_abi_layout_and_agile_handler_com_contract() {
        assert_eq!(std::mem::size_of::<HstringHeader>(), 24);
        assert_eq!(
            std::mem::offset_of!(IClipboardStatics2Vtbl, is_history_enabled),
            10 * 8
        );
        assert_eq!(
            std::mem::offset_of!(IClipboardStatics2Vtbl, add_history_changed),
            13 * 8
        );
        assert_eq!(
            std::mem::offset_of!(IClipboardStatics2Vtbl, remove_history_changed),
            14 * 8
        );
        assert_eq!(std::mem::size_of::<IClipboardStatics2Vtbl>(), 19 * 8);
        assert_eq!(std::mem::offset_of!(EventHandlerVtbl, invoke), 3 * 8);

        // Verify COM QueryInterface / AddRef / Release / Invoke + Win32 event signaling without touching live Clipboard
        unsafe {
            let h_evt = CreateEventW(ptr::null(), 0, 0, ptr::null());
            assert!(!h_evt.is_null());
            let evt = Arc::new(SharedEventHandle(h_evt));
            let raw = HistoryChangedHandler::new_raw(Arc::clone(&evt)) as *mut c_void;

            for iid in [
                IID_IUNKNOWN,
                IID_IAGILE_OBJECT,
                IID_IEVENT_HANDLER_HISTORY_CHANGED,
            ] {
                let mut out: *mut c_void = ptr::null_mut();
                assert_eq!(handler_query_interface(raw, &iid, &mut out), S_OK);
                assert_eq!(out, raw);
                assert_eq!(handler_release(out), 1);
            }

            let mut out_bad: *mut c_void = raw;
            assert_eq!(
                handler_query_interface(raw, &IID_ICLIPBOARD_STATICS2, &mut out_bad),
                E_NOINTERFACE
            );
            assert!(out_bad.is_null());

            // Event starts non-signaled; Invoke signals it once (auto-reset)
            assert_ne!(WaitForSingleObject(evt.0, 0), WAIT_OBJECT_0);
            assert_eq!(
                handler_invoke(raw, ptr::null_mut(), ptr::null_mut()),
                S_OK
            );
            assert_eq!(WaitForSingleObject(evt.0, 50), WAIT_OBJECT_0);
            // Auto-reset cleared immediately after wait
            assert_ne!(WaitForSingleObject(evt.0, 0), WAIT_OBJECT_0);

            assert_eq!(handler_release(raw), 0);
        }
    }

    #[test]
    fn test_clipboard_history_policy_evaluation() {
        assert!(!eval_clipboard_history_policy(Some(0), Some(1)));
        assert!(!eval_clipboard_history_policy(Some(0), None));
        assert!(eval_clipboard_history_policy(Some(1), Some(1)));
        assert!(eval_clipboard_history_policy(None, Some(1)));
        assert!(!eval_clipboard_history_policy(None, Some(0)));
        assert!(!eval_clipboard_history_policy(None, None));
    }

    #[test]
    fn test_ipc_payload_and_png_roundtrip() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let pixels: [u8; 16] = [
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 128,
            ];
            writer.write_image_data(&pixels).unwrap();
        }
        let (decoded_rgba, w, h) = decode_png_to_rgba(&png_bytes).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            decoded_rgba,
            vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 128]
        );

        let c1 = RenderedCard {
            width: 2,
            height: 2,
            rgba: decoded_rgba.clone(),
            png: png_bytes.clone(),
        };
        let c2 = RenderedCard {
            width: 2,
            height: 2,
            rgba: decoded_rgba,
            png: vec![1, 2, 3, 4, 5],
        };
        let wire = encode_clipboard_ipc_payload(&[&c1, &c2]);
        let unpacked = decode_clipboard_ipc_payload(&wire).unwrap();
        assert_eq!(unpacked.len(), 2);
        assert_eq!(unpacked[0], png_bytes);
        assert_eq!(unpacked[1], vec![1, 2, 3, 4, 5]);

        let batch = encode_clipboard_ipc_payload(&[&c1, &c2, &c1, &c2]);
        assert_eq!(decode_clipboard_ipc_payload(&batch).unwrap(), [unpacked.clone(), unpacked].concat());

        assert!(decode_clipboard_ipc_payload(&0u32.to_le_bytes()).is_err());
        assert!(decode_clipboard_ipc_payload(&99u32.to_le_bytes()).is_err());
        assert!(decode_clipboard_ipc_payload(&wire[..wire.len() - 1]).is_err());
    }

    #[test]
    fn test_named_mutex_serialization() {
        let name: Vec<u16> = format!("Local\\AgentWrappedTestMutex_{}", std::process::id())
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let g1 = NamedMutexGuard::acquire_utf16(&name, 200).expect("initial acquire");
        let name_clone = name.clone();
        let contender = thread::spawn(move || NamedMutexGuard::acquire_utf16(&name_clone, 15).is_none());
        assert!(contender.join().unwrap());
        drop(g1);
        let g2 = NamedMutexGuard::acquire_utf16(&name, 200);
        assert!(g2.is_some());
    }

    #[test]
    fn test_live_combase_winrt_subscription_without_touching_clipboard() {
        let seq_before = unsafe { GetClipboardSequenceNumber() };
        let watcher = WinRtHistoryWatcher::subscribe_diag()
            .expect("RoGetActivationFactory(IClipboardStatics2) + add_HistoryChanged must succeed on Win10 1809+ / Win11");
        watcher.reset();
        drop(watcher);
        let seq_after = unsafe { GetClipboardSequenceNumber() };
        assert_eq!(
            seq_before, seq_after,
            "subscribing/unsubscribing HistoryChanged must never modify clipboard contents"
        );
    }
}
