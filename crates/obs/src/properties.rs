//! Properties dialog builder with a single unified [`Property`] handle.

use core::ffi::{CStr, c_void};
use core::marker::PhantomData;
use core::ptr::NonNull;

use crate::data::Data;
use crate::non_null;
use crate::panic::guard;

/// Bounds and step for an integer property (`add_int` / `add_int_slider`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntRange {
    pub min: i32,
    pub max: i32,
    pub step: i32,
}

impl IntRange {
    #[must_use]
    pub const fn new(min: i32, max: i32, step: i32) -> Self {
        Self { min, max, step }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextType {
    Default,
    Info,
}

impl TextType {
    fn to_sys(self) -> obs_sys::obs_text_type {
        match self {
            Self::Default => obs_sys::obs_text_type::OBS_TEXT_DEFAULT,
            Self::Info => obs_sys::obs_text_type::OBS_TEXT_INFO,
        }
    }
}

/// Marker trait for a property button callback (zero-allocation ZST trampoline).
pub trait ClickAction {
    fn clicked(property: &CStr) -> bool;
}

/// Marker trait for a property modified callback (zero-allocation ZST trampoline).
pub trait ModifiedAction {
    fn modified(property: &CStr, props: &PropertiesRef<'_>, settings: &Data<'_>) -> bool;
}

fn property_name(property: *mut obs_sys::obs_property_t) -> &'static CStr {
    if property.is_null() {
        return c"";
    }
    // SAFETY: live property owned by the properties object; returns NUL-terminated id or NULL.
    let raw = unsafe { obs_sys::obs_property_name(property) };
    if raw.is_null() {
        return c"";
    }
    // SAFETY: non-null NUL-terminated string owned by libobs for the call.
    unsafe { CStr::from_ptr(raw) }
}

unsafe extern "C" fn click_trampoline<A: ClickAction>(
    _props: *mut obs_sys::obs_properties_t,
    property: *mut obs_sys::obs_property_t,
    _data: *mut c_void,
) -> bool {
    guard("property button", false, || {
        A::clicked(property_name(property))
    })
}

unsafe extern "C" fn modified_trampoline<M: ModifiedAction>(
    props: *mut obs_sys::obs_properties_t,
    property: *mut obs_sys::obs_property_t,
    settings: *mut obs_sys::obs_data_t,
) -> bool {
    guard("property modified", false, || {
        let (Some(props), Some(settings)) = (NonNull::new(props), NonNull::new(settings)) else {
            return false;
        };
        let props = PropertiesRef(props, PhantomData);
        // SAFETY: both non-null and kept alive by libobs for the callback.
        let settings = unsafe { Data::from_raw(settings) };
        M::modified(property_name(property), &props, &settings)
    })
}

/// Non-owning view of `obs_properties_t`.
#[derive(Debug)]
pub struct PropertiesRef<'a>(NonNull<obs_sys::obs_properties_t>, PhantomData<&'a ()>);

impl PropertiesRef<'_> {
    pub fn get(&self, id: &CStr) -> Option<Property<'_>> {
        // SAFETY: live properties object; `id` is NUL-terminated.
        let ptr = unsafe { obs_sys::obs_properties_get(self.0.as_ptr(), id.as_ptr()) };
        NonNull::new(ptr).map(|p| Property(p, PhantomData))
    }
}

/// Borrowed `obs_property_t` owned by its parent [`Properties`].
#[derive(Debug, Clone, Copy)]
pub struct Property<'p>(NonNull<obs_sys::obs_property_t>, PhantomData<&'p ()>);

impl Property<'_> {
    pub fn set_visible(&self, visible: bool) {
        // SAFETY: live property owned by the borrowed properties object.
        unsafe { obs_sys::obs_property_set_visible(self.0.as_ptr(), visible) };
    }

    pub fn on_modified<M: ModifiedAction>(&self) {
        // SAFETY: live property; trampoline is a `'static` fn item.
        unsafe {
            obs_sys::obs_property_set_modified_callback(
                self.0.as_ptr(),
                Some(modified_trampoline::<M>),
            );
        }
    }

    pub fn set_suffix(&self, suffix: &CStr) {
        // SAFETY: live int property; libobs copies `suffix`.
        unsafe { obs_sys::obs_property_int_set_suffix(self.0.as_ptr(), suffix.as_ptr()) };
    }

    pub fn add_int_item(&self, name: &CStr, value: i64) {
        // SAFETY: live int-list property; libobs copies `name`.
        unsafe { obs_sys::obs_property_list_add_int(self.0.as_ptr(), name.as_ptr(), value) };
    }

    pub fn add_string_item(&self, name: &CStr, value: &CStr) {
        // SAFETY: live string-list property; libobs copies both strings.
        unsafe {
            obs_sys::obs_property_list_add_string(self.0.as_ptr(), name.as_ptr(), value.as_ptr())
        };
    }
}

/// Owned `obs_properties_t` returned from `Source::properties`.
#[derive(Debug)]
pub struct Properties(NonNull<obs_sys::obs_properties_t>);

impl Properties {
    pub fn new() -> Self {
        // SAFETY: libobs returns a fresh owned properties object.
        Self(non_null(
            unsafe { obs_sys::obs_properties_create() },
            "obs_properties_create",
        ))
    }

    pub fn set_flags(&self, flags: u32) {
        // SAFETY: live handle owned by `self`.
        unsafe { obs_sys::obs_properties_set_flags(self.0.as_ptr(), flags) };
    }

    pub fn view(&self) -> PropertiesRef<'_> {
        PropertiesRef(self.0, PhantomData)
    }

    pub fn add_text(&self, id: &CStr, description: &CStr, kind: TextType) -> Property<'_> {
        // SAFETY: live handle; libobs copies strings and owns the returned property.
        let ptr = unsafe {
            obs_sys::obs_properties_add_text(
                self.0.as_ptr(),
                id.as_ptr(),
                description.as_ptr(),
                kind.to_sys(),
            )
        };
        Property(non_null(ptr, "obs_properties_add_text"), PhantomData)
    }

    pub fn add_int(&self, id: &CStr, description: &CStr, range: IntRange) {
        // SAFETY: as above.
        unsafe {
            obs_sys::obs_properties_add_int(
                self.0.as_ptr(),
                id.as_ptr(),
                description.as_ptr(),
                range.min,
                range.max,
                range.step,
            );
        }
    }

    pub fn add_int_slider(&self, id: &CStr, description: &CStr, range: IntRange) -> Property<'_> {
        // SAFETY: as above.
        let ptr = unsafe {
            obs_sys::obs_properties_add_int_slider(
                self.0.as_ptr(),
                id.as_ptr(),
                description.as_ptr(),
                range.min,
                range.max,
                range.step,
            )
        };
        Property(non_null(ptr, "obs_properties_add_int_slider"), PhantomData)
    }

    pub fn add_bool(&self, id: &CStr, description: &CStr) {
        // SAFETY: as above.
        unsafe {
            obs_sys::obs_properties_add_bool(self.0.as_ptr(), id.as_ptr(), description.as_ptr());
        }
    }

    pub fn add_int_list(&self, id: &CStr, description: &CStr) -> Property<'_> {
        self.add_list(
            id,
            description,
            obs_sys::obs_combo_format::OBS_COMBO_FORMAT_INT,
        )
    }

    pub fn add_string_list(&self, id: &CStr, description: &CStr) -> Property<'_> {
        self.add_list(
            id,
            description,
            obs_sys::obs_combo_format::OBS_COMBO_FORMAT_STRING,
        )
    }

    fn add_list(
        &self,
        id: &CStr,
        description: &CStr,
        format: obs_sys::obs_combo_format,
    ) -> Property<'_> {
        // SAFETY: as above.
        let ptr = unsafe {
            obs_sys::obs_properties_add_list(
                self.0.as_ptr(),
                id.as_ptr(),
                description.as_ptr(),
                obs_sys::obs_combo_type::OBS_COMBO_TYPE_LIST,
                format,
            )
        };
        Property(non_null(ptr, "obs_properties_add_list"), PhantomData)
    }

    pub fn add_button<A: ClickAction>(&self, id: &CStr, text: &CStr) {
        // SAFETY: as above; trampoline is a `'static` fn item.
        unsafe {
            obs_sys::obs_properties_add_button(
                self.0.as_ptr(),
                id.as_ptr(),
                text.as_ptr(),
                Some(click_trampoline::<A>),
            );
        }
    }

    pub(crate) fn into_raw(self) -> *mut obs_sys::obs_properties_t {
        core::mem::ManuallyDrop::new(self).0.as_ptr()
    }
}

impl Default for Properties {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Properties {
    fn drop(&mut self) {
        // SAFETY: owned properties object; destroyed once.
        unsafe { obs_sys::obs_properties_destroy(self.0.as_ptr()) };
    }
}
