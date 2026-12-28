//! obs-websocket vendor API (API version 3) over libobs's global proc handler.

use core::ffi::{CStr, c_void};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::data::Data;
use crate::panic::guard_unit;
use crate::proc::{CallData, ProcHandler};

static PH: AtomicPtr<obs_sys::proc_handler_t> = AtomicPtr::new(core::ptr::null_mut());

/// Plain function pointer callback for an obs-websocket vendor request.
pub type RequestFn = fn(Data<'_>, Data<'_>);

fn vendor_ph() -> Option<ProcHandler<'static>> {
    let cached = PH.load(Ordering::Acquire);
    if let Some(ptr) = NonNull::new(cached) {
        // SAFETY: obs-websocket's proc handler lives for the life of the process.
        return Some(unsafe { ProcHandler::from_raw(ptr) });
    }

    // SAFETY: global handler exists once `obs_startup` ran.
    let global = NonNull::new(unsafe { obs_sys::obs_get_proc_handler() })?;
    // SAFETY: libobs owns the global handler for the life of the process.
    let global = unsafe { ProcHandler::from_raw(global) };

    let mut cd = CallData::new();
    if !global.call(c"obs_websocket_api_get_ph", &mut cd) {
        return None;
    }
    let ptr = NonNull::new(cd.get_ptr(c"ph")?.cast::<obs_sys::proc_handler_t>())?;
    PH.store(ptr.as_ptr(), Ordering::Release);
    // SAFETY: as above.
    Some(unsafe { ProcHandler::from_raw(ptr) })
}

/// obs-websocket's API version, or `None` when obs-websocket is not loaded.
pub fn api_version() -> Option<u32> {
    let ph = vendor_ph()?;
    let mut cd = CallData::new();
    if !ph.call(c"get_api_version", &mut cd) {
        return Some(1);
    }
    Some(cd.get_i64(c"version").unwrap_or(0) as u32)
}

/// Registered obs-websocket vendor handle.
#[derive(Debug, Clone, Copy)]
pub struct Vendor(*mut c_void);

// SAFETY: obs-websocket vendor handles are thread-safe opaque pointers.
unsafe impl Send for Vendor {}
// SAFETY: obs-websocket vendor handles are thread-safe opaque pointers.
unsafe impl Sync for Vendor {}

/// Register a vendor; returns `None` when obs-websocket is absent.
pub fn register_vendor(name: &CStr) -> Option<Vendor> {
    let ph = vendor_ph()?;
    let mut cd = CallData::new();
    cd.set_str(c"name", name);
    ph.call(c"vendor_register", &mut cd);
    let vendor = cd.get_ptr(c"vendor")?;
    (!vendor.is_null()).then_some(Vendor(vendor))
}

impl Vendor {
    /// Register a request handler. Uses a plain function pointer passed directly
    /// through `priv_data` with zero heap allocation or `ManuallyDrop` wrappers.
    pub fn register_request(&self, request_type: &CStr, callback: RequestFn) -> bool {
        let Some(ph) = vendor_ph() else {
            return false;
        };
        let record = obs_sys::obs_websocket_request_callback {
            callback: Some(request_trampoline),
            priv_data: callback as *mut c_void,
        };
        let mut cd = CallData::new();
        cd.set_str(c"type", request_type);
        cd.set_ptr(c"callback", (&raw const record).cast_mut().cast::<c_void>());
        cd.set_ptr(c"vendor", self.0);
        ph.call(c"vendor_request_register", &mut cd);
        cd.get_bool(c"success").unwrap_or(false)
    }
}

unsafe extern "C" fn request_trampoline(
    request_data: *mut obs_sys::obs_data_t,
    response_data: *mut obs_sys::obs_data_t,
    priv_data: *mut c_void,
) {
    guard_unit("websocket vendor request", || {
        let (Some(request), Some(response), false) = (
            NonNull::new(request_data),
            NonNull::new(response_data),
            priv_data.is_null(),
        ) else {
            return;
        };
        // SAFETY: `priv_data` was cast from a `RequestFn` pointer in `register_request`.
        let callback: RequestFn = unsafe { core::mem::transmute(priv_data) };
        // SAFETY: both `obs_data_t` objects are owned by obs-websocket for the call.
        let request = unsafe { Data::from_raw(request) };
        let response = unsafe { Data::from_raw(response) };
        callback(request, response);
    });
}
