use std::ffi::c_void;
use std::ptr;

use cidre::cm;

type OSStatus = i32;
pub(crate) type CMIOObjectID = u32;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct UuidBytes {
    pub(crate) bytes: [u8; 16],
}

#[repr(C)]
struct ArrayCallbacks {
    version: isize,
    retain: Option<extern "C" fn(*const c_void, *const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void, *const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> *mut c_void>,
    equal: Option<extern "C" fn(*const c_void, *const c_void) -> u8>,
}

extern "C" fn array_retain(_allocator: *const c_void, value: *const c_void) -> *const c_void {
    unsafe { CFRetain(value.cast_mut()) as *const c_void }
}

extern "C" fn array_release(_allocator: *const c_void, value: *const c_void) {
    unsafe {
        CFRelease(value.cast_mut());
    }
}

static ARRAY_CALLBACKS: ArrayCallbacks = ArrayCallbacks {
    version: 0,
    retain: Some(array_retain),
    release: Some(array_release),
    copy_description: None,
    equal: None,
};

pub(crate) unsafe fn array_with_one(value: *mut c_void) -> *mut c_void {
    let values = [value as *const c_void];
    unsafe { CFArrayCreate(ptr::null(), values.as_ptr(), 1, &ARRAY_CALLBACKS) }
}

#[link(name = "CoreMediaIO", kind = "framework")]
unsafe extern "C" {
    pub(crate) fn CMIOObjectCreate(
        owning_plugin: *mut c_void,
        owning_object: CMIOObjectID,
        class_id: u32,
        object_id: *mut CMIOObjectID,
    ) -> OSStatus;

    pub(crate) fn CMIOObjectsPublishedAndDied(
        owning_plugin: *mut c_void,
        owning_object: CMIOObjectID,
        number_published: u32,
        published: *const CMIOObjectID,
        number_dead: u32,
        dead: *const CMIOObjectID,
    ) -> OSStatus;

    pub(crate) fn CMIOStreamClockCreate(
        allocator: *const c_void,
        name: *const c_void,
        source_identifier: *const c_void,
        get_time_call_minimum_interval: cm::Time,
        number_of_events_for_rate_smoothing: u32,
        number_of_averages_for_rate_smoothing: u32,
        clock: *mut *mut c_void,
    ) -> OSStatus;

    pub(crate) fn CMIOStreamClockPostTimingEvent(
        event_time: cm::Time,
        host_time: u64,
        resynchronize: u8,
        clock: *mut c_void,
    ) -> OSStatus;

    pub(crate) fn CMIOStreamClockInvalidate(clock: *mut c_void) -> OSStatus;

    pub(crate) fn CMIOSampleBufferCreateForImageBuffer(
        allocator: *const c_void,
        image_buffer: *const c_void,
        format_description: *const c_void,
        sample_timing: *const cm::SampleTimingInfo,
        sequence_number: u64,
        discontinuity_flags: u32,
        sample_buffer_out: *mut *mut c_void,
    ) -> OSStatus;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    pub(crate) fn CMVideoFormatDescriptionCreate(
        allocator: *const c_void,
        codec_type: u32,
        width: i32,
        height: i32,
        extensions: *const c_void,
        format_description_out: *mut *mut c_void,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayCreate(
        allocator: *const c_void,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const ArrayCallbacks,
    ) -> *mut c_void;

    pub(crate) fn CFRetain(value: *mut c_void) -> *mut c_void;

    pub(crate) fn CFRelease(value: *mut c_void);

    pub(crate) fn CFUUIDGetUUIDBytes(uuid: *const c_void) -> UuidBytes;
}
