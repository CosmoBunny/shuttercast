#![cfg(target_os = "macos")]

mod ffi;
mod shm;

use std::ffi::c_void;
use std::num::NonZeroU16;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cidre::{cf, cm, cv, mach};

const fn four_cc(tag: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*tag)
}

const PLUGIN_NAME: &str = "Shuttercast DAL";
const DEVICE_NAME: &str = "Shuttercast";
const DEVICE_UID: &str = "app.shuttercast.dal.camera";
const MODEL_UID: &str = "app.shuttercast.dal.model";
const STREAM_NAME: &str = "Shuttercast Stream";
const MANUFACTURER: &str = "Shuttercast";
const CLOCK_NAME: &str = "Shuttercast::Stream::clock";

const FALLBACK_WIDTH: u32 = 1280;
const FALLBACK_HEIGHT: u32 = 720;
const FPS: u32 = 30;
const QUEUE_CAPACITY: u16 = 30;

const SYSTEM_OBJECT: u32 = 1;
const CLASS_DEVICE: u32 = four_cc(b"adev");
const CLASS_STREAM: u32 = four_cc(b"astr");
const TRANSPORT_VIRTUAL: u32 = four_cc(b"virt");
const CODEC_YUVS: u32 = four_cc(b"yuvs");

const TYPE_UUID: [u8; 16] = [
    0x30, 0x01, 0x0C, 0x1C, 0x93, 0xBF, 0x11, 0xD8, 0x8B, 0x5B, 0x00, 0x0A, 0x95, 0xAF, 0x9C, 0x6A,
];
const INTERFACE_UUID: [u8; 16] = [
    0xB8, 0x9D, 0xFA, 0xBA, 0x93, 0xBF, 0x11, 0xD8, 0x8E, 0xA6, 0x00, 0x0A, 0x95, 0xAF, 0x9C, 0x6A,
];

const E_NO_INTERFACE: i32 = 0x8000_0400u32 as i32;
const E_POINTER: i32 = 0x8000_0405u32 as i32;
const HW_NO_ERROR: i32 = 0;
const HW_BAD_OBJECT: i32 = i32::from_be_bytes(*b"!obj");
const HW_UNKNOWN_PROP: i32 = i32::from_be_bytes(*b"who?");
const HW_BAD_PROP_SIZE: i32 = i32::from_be_bytes(*b"!siz");
const HW_ILLEGAL_OPERATION: i32 = i32::from_be_bytes(*b"nope");
const HW_UNSPECIFIED: i32 = i32::from_be_bytes(*b"what");
const HW_UNSUPPORTED_OPERATION: i32 = i32::from_be_bytes(*b"unop");
const HW_BAD_STREAM: i32 = i32::from_be_bytes(*b"!str");

const SEL_NAME: u32 = four_cc(b"lnam");
const SEL_MANUFACTURER: u32 = four_cc(b"lmak");
const SEL_PLUG_IN: u32 = four_cc(b"plug");
const SEL_UID: u32 = four_cc(b"uid ");
const SEL_MODEL_UID: u32 = four_cc(b"muid");
const SEL_TRANSPORT: u32 = four_cc(b"tran");
const SEL_IS_ALIVE: u32 = four_cc(b"livn");
const SEL_HAS_CHANGED: u32 = four_cc(b"diff");
const SEL_IS_RUNNING: u32 = four_cc(b"goin");
const SEL_IS_RUNNING_SOMEWHERE: u32 = four_cc(b"gone");
const SEL_CAN_BE_DEFAULT: u32 = four_cc(b"dflt");
const SEL_HOG_MODE: u32 = four_cc(b"oink");
const SEL_LATENCY: u32 = four_cc(b"ltnc");
const SEL_STREAMS: u32 = four_cc(b"stm#");
const SEL_STREAM_CONFIGURATION: u32 = four_cc(b"slay");
const SEL_EXCLUDE_NON_DAL_ACCESS: u32 = four_cc(b"ixna");
const SEL_CAN_PROCESS_AVC: u32 = four_cc(b"pmac");
const SEL_CAN_PROCESS_RS422: u32 = four_cc(b"r422");
const SEL_DEVICE_MASTER: u32 = four_cc(b"pmnh");
const SEL_DIRECTION: u32 = four_cc(b"sdir");
const SEL_FORMAT_DESCRIPTION: u32 = four_cc(b"pft ");
const SEL_FORMAT_DESCRIPTIONS: u32 = four_cc(b"pfta");
const SEL_FRAME_RATE: u32 = four_cc(b"nfrt");
const SEL_MINIMUM_FRAME_RATE: u32 = four_cc(b"mfrt");
const SEL_FRAME_RATES: u32 = four_cc(b"nfr#");
const SEL_FRAME_RATE_RANGES: u32 = four_cc(b"frrg");
const SEL_CLOCK: u32 = four_cc(b"pmcl");

const PTR_SIZE: u32 = std::mem::size_of::<*mut c_void>() as u32;
const U32_SIZE: u32 = std::mem::size_of::<u32>() as u32;
const BOOLEAN_SIZE: u32 = std::mem::size_of::<u8>() as u32;
const F64_SIZE: u32 = std::mem::size_of::<f64>() as u32;
const RANGE_SIZE: u32 = std::mem::size_of::<AudioValueRange>() as u32;
const CONFIG_SIZE: u32 = std::mem::size_of::<StreamConfiguration>() as u32;

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioValueRange {
    minimum: f64,
    maximum: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct StreamConfiguration {
    number_of_streams: u32,
    channels: [u32; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PropAddr {
    selector: u32,
    scope: u32,
    element: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObjKind {
    Plugin,
    Device,
    Stream,
    Unknown,
}

type AlteredProc = unsafe extern "C" fn(u32, *mut c_void, *mut c_void);

struct Queue {
    queue: cidre::arc::R<cm::SimpleQueue>,
    altered: Option<AlteredProc>,
    refcon: *mut c_void,
}

unsafe impl Send for Queue {}

struct Clock {
    ptr: *mut c_void,
    name: *mut c_void,
}

unsafe impl Send for Clock {}

static REF_COUNT: AtomicU32 = AtomicU32::new(0);
static PLUGIN_ID: AtomicU32 = AtomicU32::new(0);
static DEVICE_ID: AtomicU32 = AtomicU32::new(0);
static STREAM_ID: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static EXCLUDE_NON_DAL: AtomicBool = AtomicBool::new(false);
static MASTER_PID: AtomicI32 = AtomicI32::new(-1);
static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);
static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);
static PUMP: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn kind_of(object_id: u32) -> ObjKind {
    if object_id == 0 {
        return ObjKind::Unknown;
    }
    if object_id == PLUGIN_ID.load(Ordering::Acquire) {
        return ObjKind::Plugin;
    }
    if object_id == DEVICE_ID.load(Ordering::Acquire) {
        return ObjKind::Device;
    }
    if object_id == STREAM_ID.load(Ordering::Acquire) {
        return ObjKind::Stream;
    }
    ObjKind::Unknown
}

fn property_size(kind: ObjKind, selector: u32) -> Option<u32> {
    match kind {
        ObjKind::Plugin => match selector {
            SEL_NAME | SEL_MANUFACTURER => Some(PTR_SIZE),
            _ => None,
        },
        ObjKind::Device => match selector {
            SEL_NAME | SEL_MANUFACTURER | SEL_UID | SEL_MODEL_UID => Some(PTR_SIZE),
            SEL_PLUG_IN
            | SEL_TRANSPORT
            | SEL_IS_ALIVE
            | SEL_HAS_CHANGED
            | SEL_IS_RUNNING
            | SEL_IS_RUNNING_SOMEWHERE
            | SEL_CAN_BE_DEFAULT
            | SEL_HOG_MODE
            | SEL_LATENCY
            | SEL_STREAMS
            | SEL_EXCLUDE_NON_DAL_ACCESS
            | SEL_DEVICE_MASTER => Some(U32_SIZE),
            SEL_CAN_PROCESS_AVC | SEL_CAN_PROCESS_RS422 => Some(BOOLEAN_SIZE),
            SEL_STREAM_CONFIGURATION => Some(CONFIG_SIZE),
            _ => None,
        },
        ObjKind::Stream => match selector {
            SEL_NAME | SEL_FORMAT_DESCRIPTION | SEL_FORMAT_DESCRIPTIONS | SEL_CLOCK => {
                Some(PTR_SIZE)
            }
            SEL_DIRECTION | SEL_LATENCY => Some(U32_SIZE),
            SEL_FRAME_RATE | SEL_MINIMUM_FRAME_RATE | SEL_FRAME_RATES => Some(F64_SIZE),
            SEL_FRAME_RATE_RANGES => Some(RANGE_SIZE),
            _ => None,
        },
        ObjKind::Unknown => None,
    }
}

fn current_dims() -> (u32, u32) {
    shm::probe().unwrap_or((FALLBACK_WIDTH, FALLBACK_HEIGHT))
}

fn streaming() -> bool {
    RUNNING.load(Ordering::Acquire) && shm::probe().is_some()
}

fn ensure_clock() -> Option<*mut c_void> {
    let mut guard = lock(&CLOCK);
    if let Some(clock) = guard.as_ref() {
        return Some(clock.ptr);
    }
    let name = cf::String::from_str(CLOCK_NAME).into_raw().cast::<c_void>();
    let mut clock: *mut c_void = ptr::null_mut();
    let source = (&STREAM_ID as *const AtomicU32).cast::<c_void>();
    let status = unsafe {
        ffi::CMIOStreamClockCreate(
            ptr::null(),
            name,
            source,
            cm::Time::new(1, 10),
            100,
            10,
            &mut clock,
        )
    };
    if status != HW_NO_ERROR || clock.is_null() {
        unsafe {
            ffi::CFRelease(name);
        }
        return None;
    }
    *guard = Some(Clock { ptr: clock, name });
    Some(clock)
}

unsafe fn create_format_desc(out: *mut *mut c_void) -> i32 {
    let (width, height) = current_dims();
    let status = unsafe {
        ffi::CMVideoFormatDescriptionCreate(
            ptr::null(),
            CODEC_YUVS,
            width as i32,
            height as i32,
            ptr::null(),
            out,
        )
    };
    if status != HW_NO_ERROR {
        return status;
    }
    if unsafe { (*out).is_null() } {
        return HW_UNSPECIFIED;
    }
    HW_NO_ERROR
}

unsafe fn write_cf_string(data: *mut c_void, data_used: *mut u32, text: &str, needed: u32) -> i32 {
    let value = cf::String::from_str(text).into_raw().cast::<c_void>();
    unsafe {
        ptr::write_unaligned(data.cast::<*mut c_void>(), value);
        *data_used = needed;
    }
    HW_NO_ERROR
}

unsafe fn write_u32(data: *mut c_void, data_used: *mut u32, value: u32, needed: u32) -> i32 {
    unsafe {
        ptr::write_unaligned(data.cast::<u32>(), value);
        *data_used = needed;
    }
    HW_NO_ERROR
}

unsafe fn write_bool(data: *mut c_void, data_used: *mut u32, value: bool, needed: u32) -> i32 {
    unsafe {
        ptr::write_unaligned(data.cast::<u8>(), u8::from(value));
        *data_used = needed;
    }
    HW_NO_ERROR
}

unsafe fn write_i32(data: *mut c_void, data_used: *mut u32, value: i32, needed: u32) -> i32 {
    unsafe {
        ptr::write_unaligned(data.cast::<i32>(), value);
        *data_used = needed;
    }
    HW_NO_ERROR
}

unsafe fn write_f64(data: *mut c_void, data_used: *mut u32, value: f64, needed: u32) -> i32 {
    unsafe {
        ptr::write_unaligned(data.cast::<f64>(), value);
        *data_used = needed;
    }
    HW_NO_ERROR
}

unsafe fn get_device_property(
    selector: u32,
    data: *mut c_void,
    data_used: *mut u32,
    needed: u32,
) -> i32 {
    match selector {
        SEL_NAME => unsafe { write_cf_string(data, data_used, DEVICE_NAME, needed) },
        SEL_MANUFACTURER => unsafe { write_cf_string(data, data_used, MANUFACTURER, needed) },
        SEL_UID => unsafe { write_cf_string(data, data_used, DEVICE_UID, needed) },
        SEL_MODEL_UID => unsafe { write_cf_string(data, data_used, MODEL_UID, needed) },
        SEL_PLUG_IN => unsafe {
            write_u32(data, data_used, PLUGIN_ID.load(Ordering::Relaxed), needed)
        },
        SEL_TRANSPORT => unsafe { write_u32(data, data_used, TRANSPORT_VIRTUAL, needed) },
        SEL_IS_ALIVE => unsafe { write_u32(data, data_used, 1, needed) },
        SEL_HAS_CHANGED => unsafe { write_u32(data, data_used, 0, needed) },
        SEL_IS_RUNNING | SEL_IS_RUNNING_SOMEWHERE => unsafe {
            write_u32(data, data_used, u32::from(streaming()), needed)
        },
        SEL_CAN_BE_DEFAULT => unsafe { write_u32(data, data_used, 1, needed) },
        SEL_HOG_MODE => unsafe { write_i32(data, data_used, -1, needed) },
        SEL_LATENCY => unsafe { write_u32(data, data_used, 0, needed) },
        SEL_STREAMS => unsafe {
            write_u32(data, data_used, STREAM_ID.load(Ordering::Relaxed), needed)
        },
        SEL_STREAM_CONFIGURATION => unsafe {
            let config = StreamConfiguration {
                number_of_streams: 1,
                channels: [1],
            };
            ptr::write_unaligned(data.cast::<StreamConfiguration>(), config);
            *data_used = needed;
            HW_NO_ERROR
        },
        SEL_EXCLUDE_NON_DAL_ACCESS => unsafe {
            write_bool(
                data,
                data_used,
                EXCLUDE_NON_DAL.load(Ordering::Relaxed),
                needed,
            )
        },
        SEL_CAN_PROCESS_AVC | SEL_CAN_PROCESS_RS422 => unsafe {
            write_bool(data, data_used, false, needed)
        },
        SEL_DEVICE_MASTER => unsafe {
            write_i32(data, data_used, MASTER_PID.load(Ordering::Relaxed), needed)
        },
        _ => HW_UNKNOWN_PROP,
    }
}

unsafe fn get_stream_property(
    selector: u32,
    data: *mut c_void,
    data_used: *mut u32,
    needed: u32,
) -> i32 {
    match selector {
        SEL_NAME => unsafe { write_cf_string(data, data_used, STREAM_NAME, needed) },
        SEL_DIRECTION => unsafe { write_u32(data, data_used, 1, needed) },
        SEL_LATENCY => unsafe { write_u32(data, data_used, 0, needed) },
        SEL_FRAME_RATE | SEL_MINIMUM_FRAME_RATE | SEL_FRAME_RATES => unsafe {
            write_f64(data, data_used, FPS as f64, needed)
        },
        SEL_FRAME_RATE_RANGES => unsafe {
            let range = AudioValueRange {
                minimum: FPS as f64,
                maximum: FPS as f64,
            };
            ptr::write_unaligned(data.cast::<AudioValueRange>(), range);
            *data_used = needed;
            HW_NO_ERROR
        },
        SEL_FORMAT_DESCRIPTION => unsafe {
            let mut desc = ptr::null_mut();
            let status = create_format_desc(&mut desc);
            if status != HW_NO_ERROR {
                return status;
            }
            ptr::write_unaligned(data.cast::<*mut c_void>(), desc);
            *data_used = needed;
            HW_NO_ERROR
        },
        SEL_FORMAT_DESCRIPTIONS => unsafe {
            let mut desc = ptr::null_mut();
            let status = create_format_desc(&mut desc);
            if status != HW_NO_ERROR {
                return status;
            }
            let array = ffi::array_with_one(desc);
            ffi::CFRelease(desc);
            if array.is_null() {
                return HW_UNSPECIFIED;
            }
            ptr::write_unaligned(data.cast::<*mut c_void>(), array);
            *data_used = needed;
            HW_NO_ERROR
        },
        SEL_CLOCK => unsafe {
            let Some(clock) = ensure_clock() else {
                return HW_UNSPECIFIED;
            };
            let value = ffi::CFRetain(clock);
            ptr::write_unaligned(data.cast::<*mut c_void>(), value);
            *data_used = needed;
            HW_NO_ERROR
        },
        _ => HW_UNKNOWN_PROP,
    }
}

unsafe extern "C" fn query_interface(
    _plugin: *mut c_void,
    uuid: ffi::UuidBytes,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe {
        *out = ptr::null_mut();
    }
    if uuid.bytes != INTERFACE_UUID {
        return E_NO_INTERFACE;
    }
    REF_COUNT.fetch_add(1, Ordering::Relaxed);
    unsafe {
        *out = plugin_ref();
    }
    HW_NO_ERROR
}

unsafe extern "C" fn add_ref(_plugin: *mut c_void) -> u32 {
    REF_COUNT.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "C" fn release(_plugin: *mut c_void) -> u32 {
    let mut current = REF_COUNT.load(Ordering::Relaxed);
    loop {
        if current == 0 {
            return 0;
        }
        match REF_COUNT.compare_exchange_weak(
            current,
            current - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return current - 1,
            Err(actual) => current = actual,
        }
    }
}

unsafe extern "C" fn initialize(_plugin: *mut c_void) -> i32 {
    HW_UNSPECIFIED
}

unsafe extern "C" fn initialize_with_object_id(plugin: *mut c_void, object_id: u32) -> i32 {
    if object_id == 0 {
        return HW_BAD_OBJECT;
    }
    PLUGIN_ID.store(object_id, Ordering::Release);
    SHUTDOWN.store(false, Ordering::Release);
    RUNNING.store(false, Ordering::Release);
    if DEVICE_ID.load(Ordering::Acquire) != 0 {
        return HW_NO_ERROR;
    }
    let mut device = 0u32;
    let status = unsafe { ffi::CMIOObjectCreate(plugin, SYSTEM_OBJECT, CLASS_DEVICE, &mut device) };
    if status != HW_NO_ERROR || device == 0 {
        return if status != HW_NO_ERROR {
            status
        } else {
            HW_UNSPECIFIED
        };
    }
    DEVICE_ID.store(device, Ordering::Release);
    let mut stream = 0u32;
    let status = unsafe { ffi::CMIOObjectCreate(plugin, device, CLASS_STREAM, &mut stream) };
    if status != HW_NO_ERROR || stream == 0 {
        DEVICE_ID.store(0, Ordering::Release);
        return if status != HW_NO_ERROR {
            status
        } else {
            HW_UNSPECIFIED
        };
    }
    STREAM_ID.store(stream, Ordering::Release);
    let status = unsafe {
        ffi::CMIOObjectsPublishedAndDied(plugin, SYSTEM_OBJECT, 1, &device, 0, ptr::null())
    };
    if status != HW_NO_ERROR {
        DEVICE_ID.store(0, Ordering::Release);
        STREAM_ID.store(0, Ordering::Release);
        return status;
    }
    let status =
        unsafe { ffi::CMIOObjectsPublishedAndDied(plugin, device, 1, &stream, 0, ptr::null()) };
    if status != HW_NO_ERROR {
        return status;
    }
    HW_NO_ERROR
}

unsafe extern "C" fn teardown(plugin: *mut c_void) -> i32 {
    RUNNING.store(false, Ordering::Release);
    SHUTDOWN.store(true, Ordering::Release);
    let handle = lock(&PUMP).take();
    if let Some(handle) = handle {
        let _ = handle.join();
    }
    {
        let mut guard = lock(&CLOCK);
        if let Some(clock) = guard.take() {
            unsafe {
                ffi::CMIOStreamClockInvalidate(clock.ptr);
                ffi::CFRelease(clock.ptr);
                ffi::CFRelease(clock.name);
            }
        }
    }
    {
        let mut guard = lock(&QUEUE);
        *guard = None;
    }
    let stream = STREAM_ID.load(Ordering::Acquire);
    let device = DEVICE_ID.load(Ordering::Acquire);
    if device != 0 {
        if stream != 0 {
            unsafe {
                ffi::CMIOObjectsPublishedAndDied(plugin, device, 0, ptr::null(), 1, &stream);
            }
        }
        unsafe {
            ffi::CMIOObjectsPublishedAndDied(plugin, SYSTEM_OBJECT, 0, ptr::null(), 1, &device);
        }
    }
    STREAM_ID.store(0, Ordering::Release);
    DEVICE_ID.store(0, Ordering::Release);
    PLUGIN_ID.store(0, Ordering::Release);
    HW_NO_ERROR
}

unsafe extern "C" fn object_show(_plugin: *mut c_void, _object_id: u32) {}

unsafe extern "C" fn object_has_property(
    _plugin: *mut c_void,
    object_id: u32,
    address: *const PropAddr,
) -> u8 {
    if address.is_null() {
        return 0;
    }
    let selector = unsafe { (*address).selector };
    u8::from(property_size(kind_of(object_id), selector).is_some())
}

unsafe extern "C" fn object_is_property_settable(
    _plugin: *mut c_void,
    object_id: u32,
    address: *const PropAddr,
    is_settable: *mut u8,
) -> i32 {
    if address.is_null() || is_settable.is_null() {
        return E_POINTER;
    }
    let kind = kind_of(object_id);
    if kind == ObjKind::Unknown {
        return HW_BAD_OBJECT;
    }
    let selector = unsafe { (*address).selector };
    if property_size(kind, selector).is_none() {
        return HW_UNKNOWN_PROP;
    }
    let settable = kind == ObjKind::Device
        && matches!(selector, SEL_EXCLUDE_NON_DAL_ACCESS | SEL_DEVICE_MASTER);
    unsafe {
        *is_settable = u8::from(settable);
    }
    HW_NO_ERROR
}

unsafe extern "C" fn object_get_property_data_size(
    _plugin: *mut c_void,
    object_id: u32,
    address: *const PropAddr,
    _qualifier_size: u32,
    _qualifier: *const c_void,
    data_size: *mut u32,
) -> i32 {
    if address.is_null() || data_size.is_null() {
        return E_POINTER;
    }
    let kind = kind_of(object_id);
    if kind == ObjKind::Unknown {
        return HW_BAD_OBJECT;
    }
    let selector = unsafe { (*address).selector };
    match property_size(kind, selector) {
        Some(size) => {
            unsafe {
                *data_size = size;
            }
            HW_NO_ERROR
        }
        None => HW_UNKNOWN_PROP,
    }
}

unsafe extern "C" fn object_get_property_data(
    _plugin: *mut c_void,
    object_id: u32,
    address: *const PropAddr,
    _qualifier_size: u32,
    _qualifier: *const c_void,
    data_size: u32,
    data_used: *mut u32,
    data: *mut c_void,
) -> i32 {
    if address.is_null() || data_used.is_null() || data.is_null() {
        return E_POINTER;
    }
    let kind = kind_of(object_id);
    if kind == ObjKind::Unknown {
        return HW_BAD_OBJECT;
    }
    let selector = unsafe { (*address).selector };
    let Some(needed) = property_size(kind, selector) else {
        return HW_UNKNOWN_PROP;
    };
    if data_size < needed {
        return HW_BAD_PROP_SIZE;
    }
    match kind {
        ObjKind::Plugin => match selector {
            SEL_NAME => unsafe { write_cf_string(data, data_used, PLUGIN_NAME, needed) },
            SEL_MANUFACTURER => unsafe { write_cf_string(data, data_used, MANUFACTURER, needed) },
            _ => HW_UNKNOWN_PROP,
        },
        ObjKind::Device => unsafe { get_device_property(selector, data, data_used, needed) },
        ObjKind::Stream => unsafe { get_stream_property(selector, data, data_used, needed) },
        ObjKind::Unknown => HW_BAD_OBJECT,
    }
}

unsafe extern "C" fn object_set_property_data(
    _plugin: *mut c_void,
    object_id: u32,
    address: *const PropAddr,
    _qualifier_size: u32,
    _qualifier: *const c_void,
    data_size: u32,
    data: *const c_void,
) -> i32 {
    if address.is_null() || data.is_null() {
        return E_POINTER;
    }
    let kind = kind_of(object_id);
    if kind == ObjKind::Unknown {
        return HW_BAD_OBJECT;
    }
    let selector = unsafe { (*address).selector };
    if property_size(kind, selector).is_none() {
        return HW_UNKNOWN_PROP;
    }
    match (kind, selector) {
        (ObjKind::Device, SEL_EXCLUDE_NON_DAL_ACCESS) => {
            if data_size < U32_SIZE {
                return HW_BAD_PROP_SIZE;
            }
            let value = unsafe { ptr::read_unaligned(data.cast::<u32>()) };
            EXCLUDE_NON_DAL.store(value != 0, Ordering::Relaxed);
            HW_NO_ERROR
        }
        (ObjKind::Device, SEL_DEVICE_MASTER) => {
            if data_size < U32_SIZE {
                return HW_BAD_PROP_SIZE;
            }
            let value = unsafe { ptr::read_unaligned(data.cast::<i32>()) };
            MASTER_PID.store(value, Ordering::Relaxed);
            HW_NO_ERROR
        }
        _ => HW_ILLEGAL_OPERATION,
    }
}

unsafe extern "C" fn device_suspend(_plugin: *mut c_void, _device_id: u32) -> i32 {
    HW_NO_ERROR
}

unsafe extern "C" fn device_resume(_plugin: *mut c_void, _device_id: u32) -> i32 {
    HW_NO_ERROR
}

unsafe extern "C" fn device_start_stream(
    _plugin: *mut c_void,
    device_id: u32,
    stream_id: u32,
) -> i32 {
    if device_id != DEVICE_ID.load(Ordering::Acquire)
        || stream_id != STREAM_ID.load(Ordering::Acquire)
    {
        return HW_BAD_STREAM;
    }
    RUNNING.store(true, Ordering::Release);
    let mut pump = lock(&PUMP);
    if pump.as_ref().is_some_and(|handle| handle.is_finished()) {
        if let Some(handle) = pump.take() {
            let _ = handle.join();
        }
    }
    if pump.is_none() {
        SHUTDOWN.store(false, Ordering::Release);
        match thread::Builder::new()
            .name("shuttercast-vcam".to_string())
            .spawn(pump_loop)
        {
            Ok(handle) => *pump = Some(handle),
            Err(_) => {
                RUNNING.store(false, Ordering::Release);
                return HW_UNSPECIFIED;
            }
        }
    }
    HW_NO_ERROR
}

unsafe extern "C" fn device_stop_stream(
    _plugin: *mut c_void,
    device_id: u32,
    stream_id: u32,
) -> i32 {
    if device_id != DEVICE_ID.load(Ordering::Acquire)
        || stream_id != STREAM_ID.load(Ordering::Acquire)
    {
        return HW_BAD_STREAM;
    }
    RUNNING.store(false, Ordering::Release);
    HW_NO_ERROR
}

unsafe extern "C" fn device_process_avc_command(
    _plugin: *mut c_void,
    _device_id: u32,
    _command: *mut c_void,
) -> i32 {
    HW_UNSUPPORTED_OPERATION
}

unsafe extern "C" fn device_process_rs422_command(
    _plugin: *mut c_void,
    _device_id: u32,
    _command: *mut c_void,
) -> i32 {
    HW_UNSUPPORTED_OPERATION
}

unsafe extern "C" fn stream_copy_buffer_queue(
    _plugin: *mut c_void,
    stream_id: u32,
    altered: Option<AlteredProc>,
    refcon: *mut c_void,
    queue_out: *mut *mut c_void,
) -> i32 {
    if queue_out.is_null() {
        return E_POINTER;
    }
    if stream_id != STREAM_ID.load(Ordering::Acquire) {
        return HW_BAD_STREAM;
    }
    let mut guard = lock(&QUEUE);
    if guard.is_none() {
        let Some(capacity) = NonZeroU16::new(QUEUE_CAPACITY) else {
            return HW_UNSPECIFIED;
        };
        match cm::SimpleQueue::with_capacity(capacity) {
            Ok(queue) => {
                *guard = Some(Queue {
                    queue,
                    altered: None,
                    refcon: ptr::null_mut(),
                });
            }
            Err(_) => return HW_UNSPECIFIED,
        }
    }
    let Some(entry) = guard.as_mut() else {
        return HW_UNSPECIFIED;
    };
    entry.altered = altered;
    entry.refcon = refcon;
    let retained = unsafe { ffi::CFRetain(entry.queue.as_ptr().cast::<c_void>()) };
    unsafe {
        *queue_out = retained;
    }
    HW_NO_ERROR
}

unsafe extern "C" fn stream_deck_play(_plugin: *mut c_void, _stream_id: u32) -> i32 {
    HW_ILLEGAL_OPERATION
}

unsafe extern "C" fn stream_deck_stop(_plugin: *mut c_void, _stream_id: u32) -> i32 {
    HW_ILLEGAL_OPERATION
}

unsafe extern "C" fn stream_deck_jog(_plugin: *mut c_void, _stream_id: u32, _speed: i32) -> i32 {
    HW_ILLEGAL_OPERATION
}

unsafe extern "C" fn stream_deck_cue_to(
    _plugin: *mut c_void,
    _stream_id: u32,
    _timecode: f64,
    _play_on_cue: u8,
) -> i32 {
    HW_ILLEGAL_OPERATION
}

fn pump_once(reader: &mut shm::Reader, sequence: &mut u64, first_host: &mut u64) -> bool {
    let (width, height) = reader.dims();
    let Ok(mut pixel_buf) = cv::PixelBuf::new(
        width as usize,
        height as usize,
        cv::PixelFormat::_422_YP_CB_CR_8_YUVS,
        None,
    ) else {
        return false;
    };
    let row_bytes = width as usize * 2;
    let rows = height as usize;
    let copied = unsafe {
        if pixel_buf.lock_base_addr(cv::pixel_buffer::LockFlags::DEFAULT) != 0 {
            return false;
        }
        let dst = pixel_buf.base_address_mut().cast::<u8>();
        let stride = pixel_buf.bytes_per_row();
        let ok = reader.read_into(dst, stride, row_bytes, rows);
        let _ = pixel_buf.unlock_lock_base_addr(cv::pixel_buffer::LockFlags::DEFAULT);
        ok
    };
    if !copied {
        return false;
    }
    let Some(clock) = ensure_clock() else {
        return false;
    };
    let scale = (FPS as i32) * 100;
    let duration = cm::Time::new((scale / FPS as i32) as i64, scale);
    let host_now = mach::abs_time();
    if *first_host == 0 {
        *first_host = host_now;
    }
    let base_value = ((*first_host / 1_000_000_000) as i64) * scale as i64;
    let pts_value = base_value + duration.value * (*sequence as i64);
    let pts = cm::Time::new(pts_value, scale);
    let timing = cm::SampleTimingInfo {
        duration,
        pts,
        dts: pts,
    };
    let _ = unsafe { ffi::CMIOStreamClockPostTimingEvent(pts, host_now, 1, clock) };
    let mut format = ptr::null_mut();
    let status = unsafe {
        ffi::CMVideoFormatDescriptionCreate(
            ptr::null(),
            CODEC_YUVS,
            width as i32,
            height as i32,
            ptr::null(),
            &mut format,
        )
    };
    if status != HW_NO_ERROR || format.is_null() {
        return false;
    }
    let mut sample: *mut c_void = ptr::null_mut();
    let status = unsafe {
        ffi::CMIOSampleBufferCreateForImageBuffer(
            ptr::null(),
            pixel_buf.as_ptr().cast::<c_void>(),
            format,
            &timing,
            *sequence,
            0,
            &mut sample,
        )
    };
    unsafe {
        ffi::CFRelease(format);
    }
    if status != HW_NO_ERROR || sample.is_null() {
        return false;
    }
    *sequence += 1;
    let stream_id = STREAM_ID.load(Ordering::Relaxed);
    let (altered, refcon, enqueued) = {
        let mut guard = lock(&QUEUE);
        match guard.as_mut() {
            Some(entry) => {
                if entry.queue.fullness() >= 1.0 {
                    (None, ptr::null_mut(), false)
                } else if entry.queue.enqueue(sample).is_ok() {
                    (entry.altered, entry.refcon, true)
                } else {
                    (None, ptr::null_mut(), false)
                }
            }
            None => (None, ptr::null_mut(), false),
        }
    };
    if enqueued {
        if let Some(callback) = altered {
            unsafe {
                callback(stream_id, sample, refcon);
            }
        }
        true
    } else {
        unsafe {
            ffi::CFRelease(sample);
        }
        false
    }
}

fn pump_loop() {
    let mut reader: Option<shm::Reader> = None;
    let mut sequence: u64 = 0;
    let mut first_host: u64 = 0;
    while !SHUTDOWN.load(Ordering::Acquire) {
        if !RUNNING.load(Ordering::Acquire) {
            reader = None;
            sequence = 0;
            first_host = 0;
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        if reader.as_ref().is_some_and(|current| !current.is_current()) {
            reader = None;
        }
        if reader.is_none() {
            reader = shm::Reader::open();
        }
        let Some(current) = reader.as_mut() else {
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        if !current.pending() {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        if !pump_once(current, &mut sequence, &mut first_host) {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

struct PlugInRef(*const Interface);

unsafe impl Sync for PlugInRef {}

fn plugin_ref() -> *mut c_void {
    let _pointer: *const Interface = PLUGIN_REF.0;
    (&PLUGIN_REF as *const PlugInRef)
        .cast_mut()
        .cast::<c_void>()
}

#[repr(C)]
struct Interface {
    reserved: *mut c_void,
    query_interface: unsafe extern "C" fn(*mut c_void, ffi::UuidBytes, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "C" fn(*mut c_void) -> u32,
    release: unsafe extern "C" fn(*mut c_void) -> u32,
    initialize: unsafe extern "C" fn(*mut c_void) -> i32,
    initialize_with_object_id: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    teardown: unsafe extern "C" fn(*mut c_void) -> i32,
    object_show: unsafe extern "C" fn(*mut c_void, u32),
    object_has_property: unsafe extern "C" fn(*mut c_void, u32, *const PropAddr) -> u8,
    object_is_property_settable:
        unsafe extern "C" fn(*mut c_void, u32, *const PropAddr, *mut u8) -> i32,
    object_get_property_data_size: unsafe extern "C" fn(
        *mut c_void,
        u32,
        *const PropAddr,
        u32,
        *const c_void,
        *mut u32,
    ) -> i32,
    object_get_property_data: unsafe extern "C" fn(
        *mut c_void,
        u32,
        *const PropAddr,
        u32,
        *const c_void,
        u32,
        *mut u32,
        *mut c_void,
    ) -> i32,
    object_set_property_data: unsafe extern "C" fn(
        *mut c_void,
        u32,
        *const PropAddr,
        u32,
        *const c_void,
        u32,
        *const c_void,
    ) -> i32,
    device_suspend: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    device_resume: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    device_start_stream: unsafe extern "C" fn(*mut c_void, u32, u32) -> i32,
    device_stop_stream: unsafe extern "C" fn(*mut c_void, u32, u32) -> i32,
    device_process_avc_command: unsafe extern "C" fn(*mut c_void, u32, *mut c_void) -> i32,
    device_process_rs422_command: unsafe extern "C" fn(*mut c_void, u32, *mut c_void) -> i32,
    stream_copy_buffer_queue: unsafe extern "C" fn(
        *mut c_void,
        u32,
        Option<AlteredProc>,
        *mut c_void,
        *mut *mut c_void,
    ) -> i32,
    stream_deck_play: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    stream_deck_stop: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    stream_deck_jog: unsafe extern "C" fn(*mut c_void, u32, i32) -> i32,
    stream_deck_cue_to: unsafe extern "C" fn(*mut c_void, u32, f64, u8) -> i32,
}

unsafe impl Sync for Interface {}

static INTERFACE: Interface = Interface {
    reserved: ptr::null_mut(),
    query_interface,
    add_ref,
    release,
    initialize,
    initialize_with_object_id,
    teardown,
    object_show,
    object_has_property,
    object_is_property_settable,
    object_get_property_data_size,
    object_get_property_data,
    object_set_property_data,
    device_suspend,
    device_resume,
    device_start_stream,
    device_stop_stream,
    device_process_avc_command,
    device_process_rs422_command,
    stream_copy_buffer_queue,
    stream_deck_play,
    stream_deck_stop,
    stream_deck_jog,
    stream_deck_cue_to,
};

static PLUGIN_REF: PlugInRef = PlugInRef(&INTERFACE);

#[unsafe(no_mangle)]
pub extern "C" fn CMIOPluginInitialize(
    _allocator: *mut c_void,
    requested_type: *mut c_void,
) -> *mut c_void {
    if requested_type.is_null() {
        return ptr::null_mut();
    }
    let uuid = unsafe { ffi::CFUUIDGetUUIDBytes(requested_type) };
    if uuid.bytes != TYPE_UUID {
        return ptr::null_mut();
    }
    plugin_ref()
}
