use std::ffi::CString;
use std::os::raw::c_char;

use serde::{ser::SerializeStruct, Serialize, Serializer};

pub fn enabled() -> bool {
    unsafe { js_resource_events_enabled() }
}

pub fn loaded(regions: &[MemoryRegion<'_>], handle: u32, reference_entry_address: u32) {
    let json = serde_json::to_string(regions).expect("Could not encode resource memory regions");
    let json = CString::new(json).expect("Resource memory region JSON contains NUL");
    unsafe {
        js_resource_loaded(json.as_ptr(), handle, reference_entry_address);
    }
}

/// Borrowed memory exposed only for the duration of a synchronous JS call.
pub struct MemoryRegion<'a> {
    base_address: u32,
    data: &'a [u8],
    kind: MemoryRegionKind,
}

impl<'a> MemoryRegion<'a> {
    pub fn new(base_address: u32, data: &'a [u8], kind: MemoryRegionKind) -> Self {
        Self {
            base_address,
            data,
            kind,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryRegionKind {
    Ram,
    Rom,
}

impl Serialize for MemoryRegion<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Keep the JSON mapping in sync with TypeScript's MacMemoryRegion.
        let mut region = serializer.serialize_struct("MemoryRegion", 4)?;
        region.serialize_field("baseAddress", &self.base_address)?;
        region.serialize_field("data", &(self.data.as_ptr() as usize))?;
        region.serialize_field("length", &self.data.len())?;
        region.serialize_field("kind", &self.kind)?;
        region.end()
    }
}

extern "C" {
    fn js_resource_events_enabled() -> bool;
    fn js_resource_loaded(regions_json: *const c_char, handle: u32, reference_entry_address: u32);
}
