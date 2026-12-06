//! obs-websocket vendor extension (`GetStats`, `GetSourceList`, `GetVersion`).

use std::ffi::{CStr, CString};

use irl_core::consts;
use irl_core::stats::{FIELDS, StatKind};
use obs::{CallData, Data, DataArray, OwnedData, OwnedSource};

use crate::source::enum_irl_sources;

pub fn register() {
    let Ok(vendor_name) = CString::new(consts::VENDOR_NAME) else {
        return;
    };
    let Some(vendor) = obs::websocket::register_vendor(&vendor_name) else {
        irl_info!("obs-websocket not available; vendor requests disabled");
        return;
    };

    let requests: [(&'static CStr, obs::websocket::RequestFn); 3] = [
        (c"GetStats", get_stats),
        (c"GetSourceList", get_source_list),
        (c"GetVersion", get_version),
    ];
    for (request_type, callback) in requests {
        if !vendor.register_request(request_type, callback) {
            irl_warn!(
                "Failed to register obs-websocket vendor request '{}'",
                request_type.to_string_lossy()
            );
        }
    }
    irl_info!(
        "Registered obs-websocket vendor '{}' (obs-websocket API v{})",
        consts::VENDOR_NAME,
        obs::websocket::api_version().unwrap_or(0)
    );
}

fn respond_error(response: Data<'_>, message: &CStr) {
    response.set_bool(c"success", false);
    response.set_str(c"error", message);
}

fn resolve_source(request: Data<'_>) -> Result<OwnedSource, &'static CStr> {
    let name = request
        .get_str(c"source_name")
        .or_else(|| request.get_str(c"sourceName"));
    if let Some(name) = name {
        let cname = CString::new(name).map_err(|_| c"No source by that name")?;
        let source = obs::source::get_source_by_name(&cname).ok_or(c"No source by that name")?;
        if source.handle().unversioned_id() != consts::SOURCE_ID {
            return Err(c"That source is not an IRL Source");
        }
        return Ok(source);
    }

    let mut sources = enum_irl_sources();
    match sources.len() {
        0 => Err(c"No IRL Source exists"),
        1 => Ok(sources.swap_remove(0)),
        _ => Err(c"More than one IRL Source exists; pass source_name (see GetSourceList)"),
    }
}

fn get_stats(request: Data<'_>, response: Data<'_>) {
    let source = match resolve_source(request) {
        Ok(source) => source,
        Err(msg) => return respond_error(response, msg),
    };
    let handle = source.handle();

    let mut cd = CallData::new();
    if !handle.proc_handler().call(c"get_stats", &mut cd) {
        return respond_error(response, c"Source did not answer get_stats");
    }

    if let Ok(name) = CString::new(handle.name()) {
        response.set_str(c"source_name", &name);
    }
    for &(key, kind) in FIELDS {
        match kind {
            StatKind::Int => response.set_i64(key, cd.get_i64(key).unwrap_or(0)),
            StatKind::Float => response.set_f64(key, cd.get_f64(key).unwrap_or(0.0)),
            StatKind::Bool => response.set_bool(key, cd.get_bool(key).unwrap_or(false)),
        }
    }
    response.set_bool(c"success", true);
}

fn get_source_list(_request: Data<'_>, response: Data<'_>) {
    let array = DataArray::new();
    for owned in &enum_irl_sources() {
        let source = owned.handle();
        let entry = OwnedData::new();
        if let Ok(name) = CString::new(source.name()) {
            entry.data().set_str(c"source_name", &name);
        }
        entry.data().set_bool(c"active", source.active());
        entry.data().set_bool(c"showing", source.showing());
        array.push_back(&entry);
    }
    response.set_array(c"sources", &array);
    response.set_bool(c"success", true);
}

fn get_version(_request: Data<'_>, response: Data<'_>) {
    if let Ok(version) = CString::new(crate::PLUGIN_VERSION) {
        response.set_str(c"plugin_version", &version);
    }
    response.set_i64(c"vendor_api_version", consts::VENDOR_API_VERSION);
    response.set_i64(
        c"obs_websocket_api_version",
        i64::from(obs::websocket::api_version().unwrap_or(0)),
    );
    response.set_bool(c"success", true);
}
