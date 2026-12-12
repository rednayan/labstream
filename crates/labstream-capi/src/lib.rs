//! The C ABI of LSL.
//!
//! Every other crate in this workspace forbids raw pointers. This one is where
//! they live, because a C application reaches the library through this surface
//! and no other.
//!
//! # What this has to satisfy
//!
//! An application binds these symbols by name at load time. `pylsl` sets an
//! argument list for all 85 symbols it uses while it imports, so a missing
//! symbol stops the import before any call happens. Every name it needs is
//! therefore present here, and a function that is not implemented yet says so
//! through the error code that the header already defines.
//!
//! # Ownership
//!
//! Each handle is a `Box` that crossed the boundary through `Box::into_raw`.
//! The matching destroy call takes it back with `Box::from_raw`. A caller that
//! never destroys leaks, which matches liblsl.

#![allow(non_camel_case_types)]
#![deny(missing_docs)]

use labstream_net::{desc, ContinuousResolver, Inlet, Outlet, StreamInfo};
use labstream_wire::{Format, PackedSample, Sample, Value};
use std::ffi::{c_char, c_double, c_int, c_ulong, c_void, CStr, CString};
use std::sync::Arc;
use std::time::Duration;

// ---------------------------------------------------------------------------
// error codes and constants, from include/lsl/common.h
// ---------------------------------------------------------------------------

/// No error.
pub const LSL_NO_ERROR: i32 = 0;
/// The operation ran out of time.
pub const LSL_TIMEOUT_ERROR: i32 = -1;
/// The stream is gone.
pub const LSL_LOST_ERROR: i32 = -2;
/// An argument was wrong.
pub const LSL_ARGUMENT_ERROR: i32 = -3;
/// Anything else.
pub const LSL_INTERNAL_ERROR: i32 = -4;

/// The value that means "no fixed rate".
pub const LSL_IRREGULAR_RATE: f64 = 0.0;
/// The value that asks the reader to derive a timestamp.
pub const LSL_DEDUCED_TIMESTAMP: f64 = -1.0;

/// `src/common.h:49`. The value is major times 100 plus minor, so 1.17
/// reads as 117. It is not the patch level.
const LSL_LIBRARY_VERSION: i32 = 117;

// ---------------------------------------------------------------------------
// handles
// ---------------------------------------------------------------------------

/// The stream description handle.
pub type lsl_streaminfo = *mut c_void;
/// The outlet handle.
pub type lsl_outlet = *mut c_void;
/// The inlet handle.
pub type lsl_inlet = *mut c_void;
/// A node of the description tree.
pub type lsl_xml_ptr = *mut c_void;
/// The background resolver handle.
pub type lsl_continuous_resolver = *mut c_void;

struct InfoBox {
    info: StreamInfo,
    /// The whole document, in the shape that the C ABI needs.
    ///
    /// liblsl hands out a pointer into one pugixml document that holds every
    /// field as well as the tree, so `lsl_parent` on the description reaches
    /// `<info>` and then the document itself. `oracle/desctree.c` measures
    /// that. The same shape is built here.
    ///
    /// The struct fields stay the authority for `<info>`, and the tree stays
    /// the authority for `<desc>`. [`InfoBox::sync`] copies each one to the
    /// other. A write to an `<info>` field through the tree is therefore lost.
    /// No call of the C ABI reaches those fields except by walking up from the
    /// description, and nothing writes through that path.
    doc: Box<XmlNode>,
    c_name: CString,
    c_type: CString,
    c_source_id: CString,
    c_session_id: CString,
    c_hostname: CString,
    c_uid: CString,
}

/// The fields of `<info>`, in the order that liblsl writes them.
/// `src/stream_info_impl.cpp:60-82`.
const INFO_FIELDS: [&str; 17] = [
    "name",
    "type",
    "channel_count",
    "channel_format",
    "source_id",
    "nominal_srate",
    "version",
    "created_at",
    "uid",
    "session_id",
    "hostname",
    "v4address",
    "v4data_port",
    "v4service_port",
    "v6address",
    "v6data_port",
    "v6service_port",
];

impl InfoBox {
    /// Build a box around a description.
    fn new(info: StreamInfo) -> *mut InfoBox {
        let mut doc = XmlNode::new(desc::Kind::Element, "", "", std::ptr::null_mut());
        doc.document = true;
        let here: *mut XmlNode = &mut *doc;
        let mut node = XmlNode::new(desc::Kind::Element, "info", "", here);
        let inside: *mut XmlNode = &mut *node;
        for f in INFO_FIELDS {
            let mut e = XmlNode::new(desc::Kind::Element, f, "", inside);
            let text: *mut XmlNode = &mut *e;
            e.children
                .push(XmlNode::new(desc::Kind::Text, "", "", text));
            node.children.push(e);
        }
        node.children.push(XmlNode::from_desc(&info.desc, inside));
        doc.children.push(node);

        let c_name = to_cstring(&info.name);
        let c_type = to_cstring(&info.stream_type);
        let c_source_id = to_cstring(&info.source_id);
        let c_session_id = to_cstring(&info.session_id);
        let c_hostname = to_cstring(&info.hostname);
        let c_uid = to_cstring(&info.uid);
        let mut b = Box::new(InfoBox {
            info,
            doc,
            c_name,
            c_type,
            c_source_id,
            c_session_id,
            c_hostname,
            c_uid,
        });
        b.write_fields();
        Box::into_raw(b)
    }

    /// The `<info>` element.
    fn info_node(&mut self) -> &mut XmlNode {
        &mut self.doc.children[0]
    }

    /// The `<desc>` element.
    fn desc_node(&mut self) -> &mut XmlNode {
        let last = self.info_node().children.len() - 1;
        &mut self.info_node().children[last]
    }

    /// Copy the struct fields into `<info>`.
    fn write_fields(&mut self) {
        let text = field_text(&self.info);
        let node = self.info_node();
        for (k, v) in text.iter().enumerate() {
            node.children[k].children[0].set_value(v.clone());
        }
    }

    /// Copy the tree that the application edited back into the description.
    fn sync(&mut self) {
        let mut tree = self.desc_node().to_desc();
        tree.name = "desc".to_string();
        self.info.desc = tree;
        self.write_fields();
    }
}

/// The text of every field of `<info>`, in the order of [`INFO_FIELDS`].
fn field_text(info: &StreamInfo) -> Vec<String> {
    vec![
        info.name.clone(),
        info.stream_type.clone(),
        info.channel_count.to_string(),
        labstream_net::info::format_name(info.format).to_string(),
        info.source_id.clone(),
        labstream_net::info::show_point_16(info.nominal_srate),
        labstream_net::info::show_point_16(info.version as f64 / 100.0),
        labstream_net::info::show_point_16(info.created_at),
        info.uid.clone(),
        info.session_id.clone(),
        info.hostname.clone(),
        String::new(),
        info.v4data_port.to_string(),
        info.v4service_port.to_string(),
        String::new(),
        "0".to_string(),
        "0".to_string(),
    ]
}

/// One node of the description tree.
///
/// liblsl holds this in pugixml, and the C ABI hands out a pointer to one
/// node (`src/lsl_xml_element_c.cpp`). A pointer stays valid while the
/// application adds nodes around it, so every node lives in its own
/// allocation and every node knows its parent.
#[derive(Debug)]
struct XmlNode {
    kind: desc::Kind,
    name: String,
    name_c: CString,
    value: String,
    value_c: CString,
    attrs: Vec<(String, String)>,
    /// True for the node that holds the whole document. liblsl reports that
    /// node as text, because its type is not an element
    /// (`src/lsl_xml_element_c.cpp:35`).
    document: bool,
    // The box is not spare. A C caller holds a pointer to a node while it adds
    // more nodes around it. A `Vec<XmlNode>` moves its contents when it grows,
    // and every pointer the caller holds then names freed memory.
    #[allow(clippy::vec_box)]
    children: Vec<Box<XmlNode>>,
    /// The node above this one. Null at the root of the tree.
    parent: *mut XmlNode,
}

impl XmlNode {
    fn new(kind: desc::Kind, name: &str, value: &str, parent: *mut XmlNode) -> Box<XmlNode> {
        Box::new(XmlNode {
            kind,
            name: name.to_string(),
            name_c: to_cstring(name),
            value: value.to_string(),
            value_c: to_cstring(value),
            attrs: Vec::new(),
            document: false,
            children: Vec::new(),
            parent,
        })
    }

    fn set_name(&mut self, name: String) {
        self.name_c = to_cstring(&name);
        self.name = name;
    }

    fn set_value(&mut self, value: String) {
        self.value_c = to_cstring(&value);
        self.value = value;
    }

    /// Copy a safe tree in, and link every node to its parent.
    fn from_desc(src: &desc::Node, parent: *mut XmlNode) -> Box<XmlNode> {
        let mut me = Box::new(XmlNode {
            kind: src.kind,
            name: src.name.clone(),
            name_c: to_cstring(&src.name),
            value: src.value.clone(),
            value_c: to_cstring(&src.value),
            attrs: src.attrs.clone(),
            document: false,
            children: Vec::new(),
            parent,
        });
        let here: *mut XmlNode = &mut *me;
        for c in &src.children {
            me.children.push(XmlNode::from_desc(c, here));
        }
        me
    }

    /// Copy the tree back out.
    fn to_desc(&self) -> desc::Node {
        desc::Node {
            kind: self.kind,
            name: self.name.clone(),
            value: self.value.clone(),
            attrs: self.attrs.clone(),
            children: self.children.iter().map(|c| c.to_desc()).collect(),
        }
    }

    /// Where this node sits in the list of its parent.
    ///
    /// # Safety
    /// The parent pointer must be null or name a live node.
    unsafe fn index_in_parent(&self) -> Option<(*mut XmlNode, usize)> {
        let p = self.parent.as_mut()?;
        let me = self as *const XmlNode;
        let k = p.children.iter().position(|c| std::ptr::eq(&**c, me))?;
        Some((p, k))
    }
}

struct OutletBox {
    outlet: Outlet,
    info: StreamInfo,
}

/// Cap C timeouts at ten years so `Duration::from_secs_f64` never panics on
/// `LSL_FOREVER`, `INFINITY`, `NaN`, or negative values.
const MAX_TIMEOUT_SECS: f64 = 315_360_000.0;

fn safe_timeout(seconds: c_double) -> Duration {
    if !seconds.is_finite() {
        return if seconds.is_sign_positive() && !seconds.is_nan() {
            Duration::from_secs_f64(MAX_TIMEOUT_SECS)
        } else {
            Duration::ZERO
        };
    }
    if seconds <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(seconds.min(MAX_TIMEOUT_SECS))
    }
}

fn is_connection_lost_err(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::NotConnected
    )
}

struct InletBox {
    inlet: Option<Inlet>,
    info: StreamInfo,
    buffer_samples: i32,
    recover: bool,
    selection: Option<labstream_net::SelectParam>,
    postproc: u32,
    device_delay: Option<f64>,
    /// The half-time of the smoothing filter, in seconds.
    /// `src/api_config.cpp` names 90 as the default.
    halftime: f32,
    /// Reusable packed sample buffer for chunk pulls.
    scratch: Vec<PackedSample>,
}

impl InletBox {
    /// Active channel count, accounting for negotiated `select/1` projection.
    fn effective_channel_count(&self) -> usize {
        if let Some(i) = self.inlet.as_ref() {
            i.info().channel_count as usize
        } else if let Some(sel) = &self.selection {
            sel.output_channels(self.info.channel_count as usize)
        } else {
            self.info.channel_count as usize
        }
    }

    /// Open the stream if it is not open yet.
    ///
    /// liblsl starts the reader on the first pull, so `lsl_open_stream` is not
    /// required (`src/data_receiver.cpp:88`). An application that pulls
    /// straight after it creates the inlet must get samples, not an error.
    fn ensure_open(&mut self, timeout: c_double, for_pull: bool) -> Result<(), i32> {
        if let Some(i) = self.inlet.as_ref() {
            return if !for_pull && i.is_lost() {
                Err(LSL_LOST_ERROR)
            } else {
                Ok(())
            };
        }
        let requested = safe_timeout(timeout);
        if !for_pull && requested.is_zero() {
            return Err(LSL_TIMEOUT_ERROR);
        }
        let t = if for_pull && requested.is_zero() {
            Duration::from_millis(50)
        } else {
            requested
        };
        let opened = if let Some(sel) = &self.selection {
            Inlet::open_selected(
                &self.info,
                t,
                self.buffer_samples,
                self.recover,
                sel.clone(),
            )
        } else if self.recover {
            Inlet::open_recovering(&self.info, t, self.buffer_samples)
        } else {
            Inlet::open_with_buffer(&self.info, t, self.buffer_samples)
        };
        match opened {
            Ok(mut i) => {
                i.set_smoothing_halftime(self.halftime);
                if self.postproc != 0 {
                    i.set_postprocessing(self.postproc);
                }
                if let Some(delay) = self.device_delay {
                    i.set_device_delay(delay);
                }
                self.inlet = Some(i);
                Ok(())
            }
            Err(e) => {
                if is_connection_lost_err(&e) && (!self.recover || !self.info.is_recoverable()) {
                    Err(LSL_LOST_ERROR)
                } else if for_pull {
                    Err(LSL_NO_ERROR)
                } else {
                    Err(LSL_TIMEOUT_ERROR)
                }
            }
        }
    }
}

fn format_from_c(v: c_int) -> Format {
    Format::from_u8(v as u8).unwrap_or(Format::Undefined)
}

/// Read a C string, treating a null pointer as empty.
///
/// # Safety
/// The pointer must be null or a valid zero-terminated string.
unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

/// Read raw bytes from a C string, treating a null pointer as empty.
///
/// # Safety
/// The pointer must be null or a valid zero-terminated string.
unsafe fn cstr_bytes(p: *const c_char) -> Vec<u8> {
    if p.is_null() {
        Vec::new()
    } else {
        CStr::from_ptr(p).to_bytes().to_vec()
    }
}

/// Hand a buffer of bytes to the caller, with a zero after them.
///
/// liblsl allocates these with `malloc` and frees them with `free`
/// (`src/lsl_streaminfo_c.cpp:63`, `src/common.cpp:53`). The same allocator
/// has to be used here. A C application is allowed to call `free` on the
/// result, and a Rust allocation would corrupt the heap.
fn out_bytes(bytes: &[u8]) -> *mut c_char {
    // SAFETY: the size is the length plus one byte for the terminator, and
    // every byte of the result is written before it is handed out.
    unsafe {
        let p = libc::malloc(bytes.len() + 1) as *mut u8;
        if p.is_null() {
            return std::ptr::null_mut();
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        *p.add(bytes.len()) = 0;
        p as *mut c_char
    }
}

/// Hand a string to the caller. The caller frees it with `lsl_destroy_string`.
fn out_string(s: &str) -> *mut c_char {
    out_bytes(s.as_bytes())
}

/// Empty zero-terminated C string for null or empty getters.
const EMPTY_CSTR: *const c_char = b"\0".as_ptr() as *const c_char;

/// Build information returned by [`lsl_library_info`].
const LIB_INFO_CSTR: *const c_char = concat!(
    "labstream ",
    env!("CARGO_PKG_VERSION"),
    " (protocol 1.10)\0"
)
.as_ptr() as *const c_char;

/// Convert a Rust string into an owned `CString`, truncating at any interior
/// zero byte.
fn to_cstring(s: &str) -> CString {
    CString::new(s.split('\0').next().unwrap_or("")).unwrap()
}

// ---------------------------------------------------------------------------
// library information
// ---------------------------------------------------------------------------

/// The protocol version that this build speaks.
#[no_mangle]
pub extern "C" fn lsl_protocol_version() -> i32 {
    labstream_net::config::get().use_protocol_version
}

/// The library version.
#[no_mangle]
pub extern "C" fn lsl_library_version() -> i32 {
    LSL_LIBRARY_VERSION
}

/// A line of text describing this build.
#[no_mangle]
pub extern "C" fn lsl_library_info() -> *const c_char {
    LIB_INFO_CSTR
}

/// The clock that timestamps use. SPEC.md 3.0.
#[no_mangle]
pub extern "C" fn lsl_local_clock() -> c_double {
    labstream_net::clock()
}

/// Free a string that the library returned.
///
/// # Safety
/// The pointer must have come from this library and must not be used again.
#[no_mangle]
pub unsafe extern "C" fn lsl_destroy_string(s: *mut c_char) {
    if !s.is_null() {
        libc::free(s as *mut c_void);
    }
}

// ---------------------------------------------------------------------------
// the stream description
// ---------------------------------------------------------------------------

/// Build a stream description.
///
/// # Safety
/// Every string pointer must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_streaminfo(
    name: *const c_char,
    stype: *const c_char,
    channel_count: c_int,
    nominal_srate: c_double,
    channel_format: c_int,
    source_id: *const c_char,
) -> lsl_streaminfo {
    if name.is_null()
        || channel_count < 0
        || !nominal_srate.is_finite()
        || nominal_srate < 0.0
        || !(0..=7).contains(&channel_format)
    {
        return std::ptr::null_mut();
    }
    let name_str = cstr(name);
    if name_str.is_empty() {
        return std::ptr::null_mut();
    }
    let mut info = StreamInfo::new(
        &name_str,
        &cstr(stype),
        channel_count as u32,
        format_from_c(channel_format),
        nominal_srate,
    );
    info.source_id = cstr(source_id);
    InfoBox::new(info) as lsl_streaminfo
}

/// Release a stream description.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_destroy_streaminfo(info: lsl_streaminfo) {
    if !info.is_null() {
        drop(Box::from_raw(info as *mut InfoBox));
    }
}

/// Copy a stream description.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_copy_streaminfo(info: lsl_streaminfo) -> lsl_streaminfo {
    match (info as *mut InfoBox).as_mut() {
        Some(b) => {
            b.sync();
            InfoBox::new(b.info.clone()) as lsl_streaminfo
        }
        None => std::ptr::null_mut(),
    }
}

macro_rules! info_getter_str {
    ($name:ident, $cfield:ident) => {
        /// Read a field of the description.
        ///
        /// # Safety
        /// The handle must have come from this library.
        #[no_mangle]
        pub unsafe extern "C" fn $name(info: lsl_streaminfo) -> *const c_char {
            match (info as *mut InfoBox).as_ref() {
                Some(b) => b.$cfield.as_ptr(),
                None => EMPTY_CSTR,
            }
        }
    };
}

info_getter_str!(lsl_get_name, c_name);
info_getter_str!(lsl_get_source_id, c_source_id);
info_getter_str!(lsl_get_session_id, c_session_id);
info_getter_str!(lsl_get_hostname, c_hostname);
info_getter_str!(lsl_get_uid, c_uid);

/// The content type of the stream.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_type(info: lsl_streaminfo) -> *const c_char {
    match (info as *mut InfoBox).as_ref() {
        Some(b) => b.c_type.as_ptr(),
        None => EMPTY_CSTR,
    }
}

/// The channel count.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_channel_count(info: lsl_streaminfo) -> i32 {
    match (info as *mut InfoBox).as_ref() {
        Some(b) => b.info.channel_count as i32,
        None => 0,
    }
}

/// The nominal rate. Zero means no fixed rate.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_nominal_srate(info: lsl_streaminfo) -> c_double {
    match (info as *mut InfoBox).as_ref() {
        Some(b) => b.info.nominal_srate,
        None => 0.0,
    }
}

/// The channel format.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_channel_format(info: lsl_streaminfo) -> i32 {
    match (info as *mut InfoBox).as_ref() {
        Some(b) => b.info.format as i32,
        None => 0,
    }
}

/// The clock reading when the stream was created.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_created_at(info: lsl_streaminfo) -> c_double {
    match (info as *mut InfoBox).as_ref() {
        Some(b) => b.info.created_at,
        None => 0.0,
    }
}

/// The protocol version that the sender speaks.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_version(info: lsl_streaminfo) -> i32 {
    match (info as *mut InfoBox).as_ref() {
        Some(b) => b.info.version,
        None => 0,
    }
}

/// The whole description as XML. The caller frees the result.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_xml(info: lsl_streaminfo) -> *mut c_char {
    match (info as *mut InfoBox).as_mut() {
        Some(b) => {
            b.sync();
            out_string(&b.info.to_fullinfo_xml())
        }
        None => out_string(""),
    }
}

/// The number of bytes in one channel value. Zero for a string.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_channel_bytes(info: lsl_streaminfo) -> i32 {
    match (info as *mut InfoBox).as_ref() {
        Some(b) => b.info.format.width().unwrap_or(0) as i32,
        None => 0,
    }
}

/// The number of bytes in one sample.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_sample_bytes(info: lsl_streaminfo) -> i32 {
    unsafe { lsl_get_channel_bytes(info) * lsl_get_channel_count(info) }
}

// ---------------------------------------------------------------------------
// the description tree
// ---------------------------------------------------------------------------
//
// Every call below matches one line of `src/lsl_xml_element_c.cpp`, which is a
// thin wrapper over pugixml. Three of those lines carry behavior that a reader
// of the header cannot guess:
//
//   lsl_append_child_value  returns the **parent**, not the new child.
//   lsl_value               returns nothing for an element. The text sits in a
//                           child node, so `lsl_child_value` is the call that
//                           reads it.
//   lsl_set_value           fails on an element, because pugixml only lets a
//                           text node carry a value.
//
// A null pointer stands for "no node". `lsl_empty` asks exactly that.

/// The root of the description tree.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_desc(info: lsl_streaminfo) -> lsl_xml_ptr {
    match (info as *mut InfoBox).as_mut() {
        Some(b) => b.desc_node() as *mut XmlNode as lsl_xml_ptr,
        None => std::ptr::null_mut(),
    }
}

/// Read a node pointer, or return the default when it is null.
macro_rules! node {
    ($e:expr, $bad:expr) => {
        match ($e as *mut XmlNode).as_mut() {
            Some(n) => n,
            None => return $bad,
        }
    };
}

fn as_ptr(n: &mut XmlNode) -> lsl_xml_ptr {
    n as *mut XmlNode as lsl_xml_ptr
}

// --- reading -----------------------------------------------------------

/// The name of a node. A text node has none.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_name(e: lsl_xml_ptr) -> *const c_char {
    let n = node!(e, EMPTY_CSTR);
    if !n.document && n.kind == desc::Kind::Element {
        n.name_c.as_ptr()
    } else {
        EMPTY_CSTR
    }
}

/// The value of a node.
///
/// An element carries no value of its own. Its text sits in a child node, and
/// `lsl_child_value` reads that. `src/lsl_xml_element_c.cpp:38`.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_value(e: lsl_xml_ptr) -> *const c_char {
    let n = node!(e, EMPTY_CSTR);
    if n.kind == desc::Kind::Element {
        EMPTY_CSTR
    } else {
        n.value_c.as_ptr()
    }
}

/// The text of the first child that holds text.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_child_value(e: lsl_xml_ptr) -> *const c_char {
    let n = node!(e, EMPTY_CSTR);
    match n.children.iter().find(|c| c.kind != desc::Kind::Element) {
        Some(c) => c.value_c.as_ptr(),
        None => EMPTY_CSTR,
    }
}

/// The text of the first child with this name.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_child_value_n(e: lsl_xml_ptr, name: *const c_char) -> *const c_char {
    let child = lsl_child(e, name);
    if child.is_null() {
        return EMPTY_CSTR;
    }
    lsl_child_value(child)
}

/// True when the pointer names no node.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_empty(e: lsl_xml_ptr) -> i32 {
    e.is_null() as i32
}

/// True when a node holds text rather than a tag.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_is_text(e: lsl_xml_ptr) -> i32 {
    let n = node!(e, 1);
    (n.document || n.kind != desc::Kind::Element) as i32
}

// --- moving through the tree -------------------------------------------

/// The first child of a node.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_first_child(e: lsl_xml_ptr) -> lsl_xml_ptr {
    let n = node!(e, std::ptr::null_mut());
    match n.children.first_mut() {
        Some(c) => as_ptr(c),
        None => std::ptr::null_mut(),
    }
}

/// The last child of a node.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_last_child(e: lsl_xml_ptr) -> lsl_xml_ptr {
    let n = node!(e, std::ptr::null_mut());
    match n.children.last_mut() {
        Some(c) => as_ptr(c),
        None => std::ptr::null_mut(),
    }
}

/// The node above this one.
///
/// The root of the tree is the `<desc>` element. Above it sits `<info>`, and
/// above that sits the document. `oracle/desctree.c` measures both.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_parent(e: lsl_xml_ptr) -> lsl_xml_ptr {
    let n = node!(e, std::ptr::null_mut());
    if n.parent.is_null() {
        std::ptr::null_mut()
    } else {
        n.parent as lsl_xml_ptr
    }
}

/// The first child with this name.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_child(e: lsl_xml_ptr, name: *const c_char) -> lsl_xml_ptr {
    let n = node!(e, std::ptr::null_mut());
    let want = cstr(name);
    match n.children.iter_mut().find(|c| c.name == want) {
        Some(c) => as_ptr(c),
        None => std::ptr::null_mut(),
    }
}

/// Step to a sibling.
///
/// `step` is 1 for the next one and -1 for the one before. An empty name
/// accepts any sibling.
///
/// # Safety
/// The pointer must name a node of a live description.
unsafe fn sibling(e: lsl_xml_ptr, step: isize, want: Option<String>) -> lsl_xml_ptr {
    let n = node!(e, std::ptr::null_mut());
    let (parent, here) = match n.index_in_parent() {
        Some(x) => x,
        None => return std::ptr::null_mut(),
    };
    let parent = match parent.as_mut() {
        Some(p) => p,
        None => return std::ptr::null_mut(),
    };
    let count = parent.children.len() as isize;
    let mut k = here as isize + step;
    while k >= 0 && k < count {
        let c = &mut parent.children[k as usize];
        match &want {
            None => return as_ptr(c),
            Some(w) if c.name == *w => return as_ptr(c),
            Some(_) => {}
        }
        k += step;
    }
    std::ptr::null_mut()
}

/// The sibling that follows this node.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_next_sibling(e: lsl_xml_ptr) -> lsl_xml_ptr {
    sibling(e, 1, None)
}

/// The sibling before this node.
///
/// # Safety
/// The pointer must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_previous_sibling(e: lsl_xml_ptr) -> lsl_xml_ptr {
    sibling(e, -1, None)
}

/// The next sibling with this name.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_next_sibling_n(e: lsl_xml_ptr, name: *const c_char) -> lsl_xml_ptr {
    sibling(e, 1, Some(cstr(name)))
}

/// The sibling before this one with this name.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_previous_sibling_n(
    e: lsl_xml_ptr,
    name: *const c_char,
) -> lsl_xml_ptr {
    sibling(e, -1, Some(cstr(name)))
}

// --- changing the tree -------------------------------------------------

/// Add a tag at the end and return it.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_append_child(e: lsl_xml_ptr, name: *const c_char) -> lsl_xml_ptr {
    let parent = node!(e, std::ptr::null_mut());
    let here: *mut XmlNode = parent;
    parent
        .children
        .push(XmlNode::new(desc::Kind::Element, &cstr(name), "", here));
    as_ptr(parent.children.last_mut().unwrap())
}

/// Add a tag at the start and return it.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_prepend_child(e: lsl_xml_ptr, name: *const c_char) -> lsl_xml_ptr {
    let parent = node!(e, std::ptr::null_mut());
    let here: *mut XmlNode = parent;
    parent
        .children
        .insert(0, XmlNode::new(desc::Kind::Element, &cstr(name), "", here));
    as_ptr(&mut parent.children[0])
}

/// Add a tag that holds text, at the end.
///
/// **The result is the parent**, not the new tag
/// (`src/lsl_xml_element_c.cpp:74`). An application can therefore chain
/// several calls on one node.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and both
/// strings must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_append_child_value(
    e: lsl_xml_ptr,
    name: *const c_char,
    value: *const c_char,
) -> lsl_xml_ptr {
    let child = lsl_append_child(e, name);
    if let Some(c) = (child as *mut XmlNode).as_mut() {
        let here: *mut XmlNode = c;
        c.children
            .push(XmlNode::new(desc::Kind::Text, "", &cstr(value), here));
    }
    e
}

/// Add a tag that holds text, at the start.
///
/// The result is the parent, the same way `lsl_append_child_value` returns it.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and both
/// strings must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_prepend_child_value(
    e: lsl_xml_ptr,
    name: *const c_char,
    value: *const c_char,
) -> lsl_xml_ptr {
    let child = lsl_prepend_child(e, name);
    if let Some(c) = (child as *mut XmlNode).as_mut() {
        let here: *mut XmlNode = c;
        c.children
            .push(XmlNode::new(desc::Kind::Text, "", &cstr(value), here));
    }
    e
}

/// Replace the name of a tag.
///
/// A text node has no name, and the call reports a failure for one.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_set_name(e: lsl_xml_ptr, name: *const c_char) -> i32 {
    let n = node!(e, 0);
    if n.document || n.kind != desc::Kind::Element {
        return 0;
    }
    n.set_name(cstr(name));
    1
}

/// Replace the value of a text node.
///
/// An element carries no value, and the call reports a failure for one. That
/// is what pugixml does (`src/lsl_xml_element_c.cpp:47`).
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the
/// value must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_set_value(e: lsl_xml_ptr, value: *const c_char) -> i32 {
    let n = node!(e, 0);
    if n.kind == desc::Kind::Element {
        return 0;
    }
    n.set_value(cstr(value));
    1
}

/// Replace the text of a named child.
///
/// liblsl sets the value of the **first** child of that tag, whatever it is
/// (`src/lsl_xml_element_c.cpp:69`). A tag whose first child is another tag
/// therefore reports a failure and changes nothing.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and both
/// strings must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_set_child_value(
    e: lsl_xml_ptr,
    name: *const c_char,
    value: *const c_char,
) -> i32 {
    let child = lsl_child(e, name);
    let first = lsl_first_child(child);
    lsl_set_value(first, value)
}

/// Copy a subtree in at the end, and return the copy.
///
/// # Safety
/// Both pointers must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_append_copy(e: lsl_xml_ptr, source: lsl_xml_ptr) -> lsl_xml_ptr {
    let src = match (source as *mut XmlNode).as_ref() {
        Some(s) => s.to_desc(),
        None => return std::ptr::null_mut(),
    };
    let parent = node!(e, std::ptr::null_mut());
    let here: *mut XmlNode = parent;
    parent.children.push(XmlNode::from_desc(&src, here));
    as_ptr(parent.children.last_mut().unwrap())
}

/// Copy a subtree in at the start, and return the copy.
///
/// # Safety
/// Both pointers must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_prepend_copy(e: lsl_xml_ptr, source: lsl_xml_ptr) -> lsl_xml_ptr {
    let src = match (source as *mut XmlNode).as_ref() {
        Some(s) => s.to_desc(),
        None => return std::ptr::null_mut(),
    };
    let parent = node!(e, std::ptr::null_mut());
    let here: *mut XmlNode = parent;
    parent.children.insert(0, XmlNode::from_desc(&src, here));
    as_ptr(&mut parent.children[0])
}

/// Remove the first child with this name.
///
/// # Safety
/// The pointer must be null or name a node of a live description, and the name
/// must be null or zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_remove_child_n(e: lsl_xml_ptr, name: *const c_char) {
    let n = match (e as *mut XmlNode).as_mut() {
        Some(n) => n,
        None => return,
    };
    let want = cstr(name);
    if let Some(k) = n.children.iter().position(|c| c.name == want) {
        n.children.remove(k);
    }
}

/// Remove one subtree.
///
/// Every pointer into that subtree stops being valid.
///
/// # Safety
/// Both pointers must be null or name a node of a live description.
#[no_mangle]
pub unsafe extern "C" fn lsl_remove_child(e: lsl_xml_ptr, child: lsl_xml_ptr) {
    let n = match (e as *mut XmlNode).as_mut() {
        Some(n) => n,
        None => return,
    };
    let target = child as *const XmlNode;
    if target.is_null() {
        return;
    }
    if let Some(k) = n
        .children
        .iter()
        .position(|c| std::ptr::eq(&**c as *const XmlNode, target))
    {
        n.children.remove(k);
    }
}

// ---------------------------------------------------------------------------
// the outlet
// ---------------------------------------------------------------------------

/// Publish a stream.
///
/// # Safety
/// The description handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_outlet(
    info: lsl_streaminfo,
    chunk_size: c_int,
    max_buffered: c_int,
) -> lsl_outlet {
    lsl_create_outlet_ex(info, chunk_size, max_buffered, 0)
}

/// Publish a stream, with transport flags.
///
/// # Safety
/// The description handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_outlet_ex(
    info: lsl_streaminfo,
    chunk_size: c_int,
    max_buffered: c_int,
    flags: c_int,
) -> lsl_outlet {
    let b = match (info as *mut InfoBox).as_mut() {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    const BUFSIZE_SAMPLES: c_int = 1;
    const BUFSIZE_THOUSANDTHS: c_int = 2;
    const SYNC_BLOCKING: c_int = 4;
    if (flags & BUFSIZE_SAMPLES) != 0 && (flags & BUFSIZE_THOUSANDTHS) != 0 {
        return std::ptr::null_mut();
    }
    // liblsl builds the answer for `LSL:fullinfo` once, when the server starts
    // (`src/tcp_server.cpp:378`). A change to the tree after this call never
    // reaches a consumer, on either implementation.
    b.sync();
    let max_buffered_samples = b.info.buffer_samples(max_buffered, flags as u32) as usize;
    let opts = labstream_net::OutletOptions {
        chunk_size: chunk_size.max(0) as usize,
        max_buffered_samples,
        sync_mode: (flags & SYNC_BLOCKING) != 0,
        history_limits: None,
    };
    match Outlet::new_with_options(b.info.clone(), opts) {
        Ok(outlet) => {
            let published = outlet.info().clone();
            Box::into_raw(Box::new(OutletBox {
                outlet,
                info: published,
            })) as lsl_outlet
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Stop a stream.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_destroy_outlet(out: lsl_outlet) {
    if !out.is_null() {
        drop(Box::from_raw(out as *mut OutletBox));
    }
}

/// The description that an outlet publishes.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_info(out: lsl_outlet) -> lsl_streaminfo {
    match (out as *mut OutletBox).as_ref() {
        Some(b) => InfoBox::new(b.info.clone()) as lsl_streaminfo,
        None => std::ptr::null_mut(),
    }
}

/// True when at least one consumer is connected.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_have_consumers(out: lsl_outlet) -> i32 {
    match (out as *mut OutletBox).as_ref() {
        Some(b) => (b.outlet.consumer_count() > 0) as i32,
        None => 0,
    }
}

/// Wait until a consumer connects.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_wait_for_consumers(out: lsl_outlet, timeout: c_double) -> i32 {
    match (out as *mut OutletBox).as_ref() {
        Some(b) => b.outlet.wait_for_consumers(safe_timeout(timeout)) as i32,
        None => 0,
    }
}

unsafe fn push_packed_numeric<T>(
    out: lsl_outlet,
    data: *const T,
    format: Format,
    timestamp: c_double,
    _pushthrough: c_int,
) -> i32 {
    if data.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let b = match (out as *mut OutletBox).as_ref() {
        Some(b) => b,
        None => return LSL_ARGUMENT_ERROR,
    };
    if b.info.format == Format::Undefined {
        return LSL_ARGUMENT_ERROR;
    }
    let n = b.info.channel_count as usize;
    let t = if timestamp == 0.0 {
        labstream_net::clock()
    } else {
        timestamp
    };
    let byte_len = n * std::mem::size_of::<T>();
    let raw = std::slice::from_raw_parts(data as *const u8, byte_len);
    if format == b.info.format {
        b.outlet.push_numeric_raw(t, format, raw);
    } else {
        let Some(conv) =
            PackedSample::from_raw_bytes(t, format, Arc::from(raw)).convert_to(b.info.format)
        else {
            return LSL_ARGUMENT_ERROR;
        };
        b.outlet.push_packed(conv);
    }
    LSL_NO_ERROR
}

unsafe fn push_typed(
    out: lsl_outlet,
    build: impl Fn(usize) -> Value,
    timestamp: c_double,
    _pushthrough: c_int,
) -> i32 {
    let b = match (out as *mut OutletBox).as_ref() {
        Some(b) => b,
        None => return LSL_ARGUMENT_ERROR,
    };
    if b.info.format == Format::Undefined {
        return LSL_ARGUMENT_ERROR;
    }
    let n = b.info.channel_count as usize;
    // A timestamp of zero means the current clock. SPEC.md 8.3.
    let t = if timestamp == 0.0 {
        labstream_net::clock()
    } else {
        timestamp
    };
    let values: Vec<Value> = (0..n).map(&build).collect();
    let sample = Sample {
        timestamp: t,
        values,
    };
    if b.info.format == Format::String {
        b.outlet.push(&sample);
    } else {
        let Some(conv) = PackedSample::from_sample(&sample).convert_to(b.info.format) else {
            return LSL_ARGUMENT_ERROR;
        };
        b.outlet.push_packed(conv);
    }
    LSL_NO_ERROR
}

macro_rules! push_sample {
    ($name:ident, $ty:ty, $fmt:expr) => {
        /// Send one sample.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold one value for each channel.
        #[no_mangle]
        pub unsafe extern "C" fn $name(
            out: lsl_outlet,
            data: *const $ty,
            timestamp: c_double,
            pushthrough: c_int,
        ) -> i32 {
            push_packed_numeric(out, data, $fmt, timestamp, pushthrough)
        }
    };
}

push_sample!(lsl_push_sample_ftp, f32, Format::Float32);
push_sample!(lsl_push_sample_dtp, f64, Format::Double64);
push_sample!(lsl_push_sample_itp, i32, Format::Int32);
push_sample!(lsl_push_sample_stp, i16, Format::Int16);

/// Send one sample of bytes.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold one
/// value for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_ctp(
    out: lsl_outlet,
    data: *const c_char,
    timestamp: c_double,
    pushthrough: c_int,
) -> i32 {
    push_packed_numeric(out, data, Format::Int8, timestamp, pushthrough)
}
push_sample!(lsl_push_sample_ltp, i64, Format::Int64);

/// Send one sample of strings.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold one
/// zero-terminated string for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_strtp(
    out: lsl_outlet,
    data: *const *const c_char,
    timestamp: c_double,
    pushthrough: c_int,
) -> i32 {
    if data.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    push_typed(
        out,
        |i| Value::Str(cstr_bytes(*data.add(i))),
        timestamp,
        pushthrough,
    )
}

unsafe fn push_chunk_packed_numeric<T>(
    out: lsl_outlet,
    data: *const T,
    count_values: c_ulong,
    format: Format,
    timestamp: c_double,
    _pushthrough: c_int,
) -> i32 {
    let b = match (out as *mut OutletBox).as_ref() {
        Some(b) => b,
        None => return LSL_ARGUMENT_ERROR,
    };
    if b.info.format == Format::Undefined {
        return LSL_ARGUMENT_ERROR;
    }
    let chans = b.info.channel_count as usize;
    if chans == 0 {
        return LSL_ARGUMENT_ERROR;
    }
    let total = count_values as usize;
    if total % chans != 0 {
        return LSL_ARGUMENT_ERROR;
    }
    let samples = total / chans;
    if samples == 0 {
        return LSL_NO_ERROR;
    }
    if data.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let row_bytes = chans * std::mem::size_of::<T>();
    let raw = std::slice::from_raw_parts(data as *const u8, samples * row_bytes);
    let block: Vec<PackedSample> = if format == b.info.format {
        (0..samples)
            .map(|k| {
                PackedSample::from_raw_bytes(
                    0.0,
                    format,
                    Arc::from(&raw[k * row_bytes..(k + 1) * row_bytes]),
                )
            })
            .collect()
    } else {
        let mut converted = Vec::with_capacity(samples);
        for k in 0..samples {
            let s = PackedSample::from_raw_bytes(
                0.0,
                format,
                Arc::from(&raw[k * row_bytes..(k + 1) * row_bytes]),
            );
            let Some(c) = s.convert_to(b.info.format) else {
                return LSL_ARGUMENT_ERROR;
            };
            converted.push(c);
        }
        converted
    };
    b.outlet.push_chunk_owned_packed(block, timestamp);
    LSL_NO_ERROR
}

unsafe fn push_chunk_stamped_packed_numeric<T>(
    out: lsl_outlet,
    data: *const T,
    count_values: c_ulong,
    format: Format,
    stamps: *const c_double,
    _pushthrough: c_int,
) -> i32 {
    let b = match (out as *mut OutletBox).as_ref() {
        Some(b) => b,
        None => return LSL_ARGUMENT_ERROR,
    };
    if b.info.format == Format::Undefined {
        return LSL_ARGUMENT_ERROR;
    }
    let chans = b.info.channel_count as usize;
    if chans == 0 || count_values as usize % chans != 0 {
        return LSL_ARGUMENT_ERROR;
    }
    let samples = count_values as usize / chans;
    if samples == 0 {
        return LSL_NO_ERROR;
    }
    if data.is_null() || stamps.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let row_bytes = chans * std::mem::size_of::<T>();
    let raw = std::slice::from_raw_parts(data as *const u8, samples * row_bytes);
    let stamp_slice = std::slice::from_raw_parts(stamps, samples);
    if format == b.info.format {
        b.outlet
            .push_chunk_numeric_raw(format, raw, row_bytes, stamp_slice);
    } else {
        let mut block = Vec::with_capacity(samples);
        for (k, &ts) in stamp_slice.iter().enumerate() {
            let s = PackedSample::from_raw_bytes(
                ts,
                format,
                Arc::from(&raw[k * row_bytes..(k + 1) * row_bytes]),
            );
            let Some(c) = s.convert_to(b.info.format) else {
                return LSL_ARGUMENT_ERROR;
            };
            block.push(c);
        }
        b.outlet.push_samples_packed(block);
    }
    LSL_NO_ERROR
}

/// Send several samples that share one timestamp. SPEC.md 9.2.
///
/// The timestamp names the **last** sample. A stream with a rate counts
/// backward from it, so the first sample of the chunk is dated
/// `timestamp - (count - 1) / rate`. Only that first sample carries a
/// timestamp on the wire. The rest carry the deduced tag.
unsafe fn push_chunk_typed(
    out: lsl_outlet,
    count_values: c_ulong,
    build: impl Fn(usize) -> Value,
    timestamp: c_double,
    _pushthrough: c_int,
) -> i32 {
    let b = match (out as *mut OutletBox).as_ref() {
        Some(b) => b,
        None => return LSL_ARGUMENT_ERROR,
    };
    if b.info.format == Format::Undefined {
        return LSL_ARGUMENT_ERROR;
    }
    let chans = b.info.channel_count as usize;
    if chans == 0 {
        return LSL_ARGUMENT_ERROR;
    }
    let total = count_values as usize;
    if total % chans != 0 {
        // A buffer that is not a whole number of samples is an error.
        return LSL_ARGUMENT_ERROR;
    }
    let samples = total / chans;
    if samples == 0 {
        return LSL_NO_ERROR;
    }

    // One call for the whole chunk, so a consumer gets it with one write.
    let block: Vec<Sample> = (0..samples)
        .map(|k| Sample {
            timestamp: 0.0,
            values: (0..chans).map(|c| build(k * chans + c)).collect(),
        })
        .collect();
    if b.info.format == Format::String {
        b.outlet.push_chunk(&block, timestamp);
    } else {
        let mut packed = Vec::with_capacity(block.len());
        for s in &block {
            let Some(c) = PackedSample::from_sample(s).convert_to(b.info.format) else {
                return LSL_ARGUMENT_ERROR;
            };
            packed.push(c);
        }
        b.outlet.push_chunk_owned_packed(packed, timestamp);
    }
    LSL_NO_ERROR
}

/// Send several samples, each with its own timestamp.
unsafe fn push_chunk_stamped(
    out: lsl_outlet,
    count_values: c_ulong,
    build: impl Fn(usize) -> Value,
    stamps: *const c_double,
    _pushthrough: c_int,
) -> i32 {
    let b = match (out as *mut OutletBox).as_ref() {
        Some(b) => b,
        None => return LSL_ARGUMENT_ERROR,
    };
    if b.info.format == Format::Undefined {
        return LSL_ARGUMENT_ERROR;
    }
    let chans = b.info.channel_count as usize;
    if chans == 0 || count_values as usize % chans != 0 {
        return LSL_ARGUMENT_ERROR;
    }
    let samples = count_values as usize / chans;
    if samples == 0 {
        return LSL_NO_ERROR;
    }
    if stamps.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    // One call for the whole chunk, so a consumer gets it with one write.
    // `push_samples` replaces a timestamp of zero with the current clock.
    let block: Vec<Sample> = (0..samples)
        .map(|k| Sample {
            timestamp: *stamps.add(k),
            values: (0..chans).map(|c| build(k * chans + c)).collect(),
        })
        .collect();
    if b.info.format == Format::String {
        b.outlet.push_samples(block);
    } else {
        let mut packed = Vec::with_capacity(block.len());
        for s in &block {
            let Some(c) = PackedSample::from_sample(s).convert_to(b.info.format) else {
                return LSL_ARGUMENT_ERROR;
            };
            packed.push(c);
        }
        b.outlet.push_samples_packed(packed);
    }
    LSL_NO_ERROR
}

macro_rules! push_chunk_numeric {
    ($tp:ident, $tnp:ident, $ty:ty, $fmt:expr) => {
        /// Send several samples that share one timestamp. SPEC.md 9.2.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold `data_elements` values.
        #[no_mangle]
        pub unsafe extern "C" fn $tp(
            out: lsl_outlet,
            data: *const $ty,
            data_elements: c_ulong,
            timestamp: c_double,
            pushthrough: c_int,
        ) -> i32 {
            push_chunk_packed_numeric(out, data, data_elements, $fmt, timestamp, pushthrough)
        }

        /// Send several samples, each with its own timestamp.
        ///
        /// # Safety
        /// The handle must have come from this library, the data buffer must
        /// hold `data_elements` values, and the timestamp buffer must hold one
        /// value for each sample.
        #[no_mangle]
        pub unsafe extern "C" fn $tnp(
            out: lsl_outlet,
            data: *const $ty,
            data_elements: c_ulong,
            stamps: *const c_double,
            pushthrough: c_int,
        ) -> i32 {
            push_chunk_stamped_packed_numeric(out, data, data_elements, $fmt, stamps, pushthrough)
        }
    };
}

macro_rules! push_chunk {
    ($tp:ident, $tnp:ident, $ty:ty, $make:expr) => {
        /// Send several samples that share one timestamp. SPEC.md 9.2.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold `data_elements` values.
        #[no_mangle]
        pub unsafe extern "C" fn $tp(
            out: lsl_outlet,
            data: *const $ty,
            data_elements: c_ulong,
            timestamp: c_double,
            pushthrough: c_int,
        ) -> i32 {
            if data_elements > 0 && data.is_null() {
                return LSL_ARGUMENT_ERROR;
            }
            let f = $make;
            push_chunk_typed(out, data_elements, |i| f(data, i), timestamp, pushthrough)
        }

        /// Send several samples, each with its own timestamp.
        ///
        /// # Safety
        /// The handle must have come from this library, the data buffer must
        /// hold `data_elements` values, and the timestamp buffer must hold one
        /// value for each sample.
        #[no_mangle]
        pub unsafe extern "C" fn $tnp(
            out: lsl_outlet,
            data: *const $ty,
            data_elements: c_ulong,
            stamps: *const c_double,
            pushthrough: c_int,
        ) -> i32 {
            if data_elements > 0 && data.is_null() {
                return LSL_ARGUMENT_ERROR;
            }
            let f = $make;
            push_chunk_stamped(out, data_elements, |i| f(data, i), stamps, pushthrough)
        }
    };
}

push_chunk_numeric!(
    lsl_push_chunk_ftp,
    lsl_push_chunk_ftnp,
    f32,
    Format::Float32
);
push_chunk_numeric!(
    lsl_push_chunk_dtp,
    lsl_push_chunk_dtnp,
    f64,
    Format::Double64
);
push_chunk_numeric!(lsl_push_chunk_itp, lsl_push_chunk_itnp, i32, Format::Int32);
push_chunk_numeric!(lsl_push_chunk_stp, lsl_push_chunk_stnp, i16, Format::Int16);
push_chunk_numeric!(
    lsl_push_chunk_ctp,
    lsl_push_chunk_ctnp,
    c_char,
    Format::Int8
);
push_chunk_numeric!(lsl_push_chunk_ltp, lsl_push_chunk_ltnp, i64, Format::Int64);
push_chunk!(
    lsl_push_chunk_strtp,
    lsl_push_chunk_strtnp,
    *const c_char,
    |d: *const *const c_char, i: usize| Value::Str(cstr_bytes(*d.add(i)))
);

// ---------------------------------------------------------------------------
// resolving
// ---------------------------------------------------------------------------

unsafe fn fill_results(
    found: Vec<StreamInfo>,
    buffer: *mut lsl_streaminfo,
    buffer_elements: u32,
) -> i32 {
    if buffer.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let n = found.len().min(buffer_elements as usize);
    for (i, info) in found.into_iter().take(n).enumerate() {
        let h = InfoBox::new(info) as lsl_streaminfo;
        *buffer.add(i) = h;
    }
    n as i32
}

/// Find every stream on the network.
///
/// # Safety
/// The buffer must hold `buffer_elements` handles.
#[no_mangle]
pub unsafe extern "C" fn lsl_resolve_all(
    buffer: *mut lsl_streaminfo,
    buffer_elements: u32,
    wait_time: c_double,
) -> i32 {
    let found = labstream_net::resolve(
        &format!("session_id='{}'", session_id()),
        0,
        safe_timeout(wait_time).max(Duration::from_millis(100)),
    )
    .unwrap_or_default();
    fill_results(found, buffer, buffer_elements)
}

/// Find every stream whose named field holds a value.
///
/// # Safety
/// The buffer must hold `buffer_elements` handles, and the strings must be
/// zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_resolve_byprop(
    buffer: *mut lsl_streaminfo,
    buffer_elements: u32,
    prop: *const c_char,
    value: *const c_char,
    minimum: c_int,
    timeout: c_double,
) -> i32 {
    let q = labstream_net::build_property_query(&session_id(), &cstr(prop), &cstr(value));
    let found = labstream_net::resolve(
        &q,
        minimum.max(0) as usize,
        safe_timeout(timeout).max(Duration::from_millis(100)),
    )
    .unwrap_or_default();
    fill_results(found, buffer, buffer_elements)
}

/// Find every stream that matches a query.
///
/// # Safety
/// The buffer must hold `buffer_elements` handles.
#[no_mangle]
pub unsafe extern "C" fn lsl_resolve_bypred(
    buffer: *mut lsl_streaminfo,
    buffer_elements: u32,
    pred: *const c_char,
    minimum: c_int,
    timeout: c_double,
) -> i32 {
    let p = cstr(pred);
    let q = if p.is_empty() {
        format!("session_id='{}'", session_id())
    } else {
        format!("session_id='{}' and {p}", session_id())
    };
    let found = labstream_net::resolve(
        &q,
        minimum.max(0) as usize,
        safe_timeout(timeout).max(Duration::from_millis(100)),
    )
    .unwrap_or_default();
    fill_results(found, buffer, buffer_elements)
}

/// Start a background resolver for every stream of this session.
///
/// The query is the one that liblsl builds with no property
/// (`src/resolver_impl.cpp:66`).
///
/// # Safety
/// The result must be released with `lsl_destroy_continuous_resolver`.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_continuous_resolver(
    forget_after: c_double,
) -> lsl_continuous_resolver {
    make_resolver(format!("session_id='{}'", session_id()), forget_after)
}

/// Start a background resolver for one field.
///
/// # Safety
/// The strings must be zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_continuous_resolver_byprop(
    prop: *const c_char,
    value: *const c_char,
    forget_after: c_double,
) -> lsl_continuous_resolver {
    let query = labstream_net::build_property_query(&session_id(), &cstr(prop), &cstr(value));
    make_resolver(query, forget_after)
}

/// Start a background resolver for a query.
///
/// liblsl joins the query to the session test with `and`
/// (`src/resolver_impl.cpp:70`), so a stream of another session never
/// matches.
///
/// # Safety
/// The string must be zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_continuous_resolver_bypred(
    pred: *const c_char,
    forget_after: c_double,
) -> lsl_continuous_resolver {
    let query = format!("session_id='{}' and {}", session_id(), cstr(pred));
    make_resolver(query, forget_after)
}

/// The session that this process belongs to. `lab.SessionID`.
fn session_id() -> String {
    labstream_net::config::get().session_id.clone()
}

fn make_resolver(query: String, forget_after: c_double) -> lsl_continuous_resolver {
    // liblsl treats a value of zero or below as "keep every stream".
    let forget = if forget_after.is_finite() && forget_after > 0.0 {
        forget_after
    } else {
        f64::INFINITY
    };
    Box::into_raw(Box::new(ContinuousResolver::new(&query, forget))) as lsl_continuous_resolver
}

/// Read what a background resolver found.
///
/// The caller releases each handle with `lsl_destroy_streaminfo`.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold
/// `buffer_elements` handles.
#[no_mangle]
pub unsafe extern "C" fn lsl_resolver_results(
    res: lsl_continuous_resolver,
    buffer: *mut lsl_streaminfo,
    buffer_elements: u32,
) -> i32 {
    let r = match (res as *mut ContinuousResolver).as_ref() {
        Some(r) => r,
        None => return LSL_ARGUMENT_ERROR,
    };
    if buffer.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let found = r.results(buffer_elements as usize);
    for (k, info) in found.iter().enumerate() {
        *buffer.add(k) = InfoBox::new(info.clone()) as lsl_streaminfo;
    }
    found.len() as i32
}

/// Stop a background resolver.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_destroy_continuous_resolver(res: lsl_continuous_resolver) {
    if !res.is_null() {
        drop(Box::from_raw(res as *mut ContinuousResolver));
    }
}

/// Subscribe to a stream.
///
/// # Safety
/// The description handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_inlet(
    info: lsl_streaminfo,
    max_buflen: c_int,
    max_chunklen: c_int,
    recover: c_int,
) -> lsl_inlet {
    lsl_create_inlet_ex(info, max_buflen, max_chunklen, recover, 0)
}

/// Subscribe to a stream, with transport flags.
///
/// The buffer length converts here, at the boundary, exactly as liblsl does
/// (`src/lsl_inlet_c.cpp:20`). The wire only ever carries samples. SPEC.md 8.6.
///
/// # Safety
/// The description handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_create_inlet_ex(
    info: lsl_streaminfo,
    max_buflen: c_int,
    _max_chunklen: c_int,
    recover: c_int,
    flags: c_int,
) -> lsl_inlet {
    let b = match (info as *mut InfoBox).as_ref() {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    if (flags & 1) != 0 && (flags & 2) != 0 {
        return std::ptr::null_mut();
    }
    let buffer_samples = b.info.buffer_samples(max_buflen, flags as u32);
    Box::into_raw(Box::new(InletBox {
        inlet: None,
        info: b.info.clone(),
        buffer_samples,
        recover: recover != 0,
        selection: None,
        postproc: 0,
        device_delay: None,
        halftime: labstream_net::config::get().smoothing_halftime,
        scratch: Vec::new(),
    })) as lsl_inlet
}

/// Subscribe to a stream with optional channel and rate selection (`select/1`,
/// `docs/roadmap.md`, step 6).
///
/// Pass null for `channels` (or `channel_count == 0`) to keep every channel.
/// Pass `decimate <= 1` to keep the full sample rate. When the outlet does not
/// support `select/1`, the inlet falls back cleanly to the full stream.
///
/// # Safety
/// `info` must be a valid handle from this library. When `channel_count > 0`,
/// `channels` must point to `channel_count` valid `u32` channel indices.
#[no_mangle]
pub unsafe extern "C" fn labstream_create_inlet_selected(
    info: lsl_streaminfo,
    max_buflen: c_int,
    _max_chunklen: c_int,
    recover: c_int,
    channels: *const u32,
    channel_count: u32,
    decimate: u32,
) -> lsl_inlet {
    let b = match (info as *mut InfoBox).as_ref() {
        Some(b) => b,
        None => return std::ptr::null_mut(),
    };
    let mut chs = Vec::new();
    if channel_count > 0 {
        if channels.is_null() {
            return std::ptr::null_mut();
        }
        let slice = std::slice::from_raw_parts(channels, channel_count as usize);
        for &idx in slice {
            let Ok(v) = u16::try_from(idx) else {
                return std::ptr::null_mut();
            };
            chs.push(v);
        }
    }
    let sel = labstream_net::SelectParam {
        decimate: decimate.max(1),
        channels: chs,
    };
    let selection = sel.is_active().then_some(sel);
    let mut effective_for_buf = b.info.clone();
    if let Some(s) = &selection {
        effective_for_buf = effective_for_buf.apply_selection(s);
    }
    let buffer_samples = effective_for_buf.buffer_samples(max_buflen, 0);
    Box::into_raw(Box::new(InletBox {
        inlet: None,
        info: b.info.clone(),
        buffer_samples,
        recover: recover != 0,
        selection,
        postproc: 0,
        device_delay: None,
        halftime: labstream_net::config::get().smoothing_halftime,
        scratch: Vec::new(),
    })) as lsl_inlet
}

/// Release an inlet.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_destroy_inlet(inlet: lsl_inlet) {
    if !inlet.is_null() {
        drop(Box::from_raw(inlet as *mut InletBox));
    }
}

/// Open the data feed.
///
/// # Safety
/// The handle must have come from this library, and `ec` must be null or point
/// to one `int32`.
#[no_mangle]
pub unsafe extern "C" fn lsl_open_stream(inlet: lsl_inlet, timeout: c_double, ec: *mut i32) {
    let b = match (inlet as *mut InletBox).as_mut() {
        Some(b) => b,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return;
        }
    };
    let code = match b.ensure_open(timeout, false) {
        Ok(()) => LSL_NO_ERROR,
        Err(code) => code,
    };
    if !ec.is_null() {
        *ec = code;
    }
}

/// Close the data feed.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_close_stream(inlet: lsl_inlet) {
    if let Some(b) = (inlet as *mut InletBox).as_mut() {
        b.inlet = None;
    }
}

/// The description of the connected stream.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_get_fullinfo(
    inlet: lsl_inlet,
    timeout: c_double,
    ec: *mut i32,
) -> lsl_streaminfo {
    let b = match (inlet as *mut InletBox).as_ref() {
        Some(b) => b,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return std::ptr::null_mut();
        }
    };
    // The short description that discovery returned carries no tree. The tree
    // travels on the data port, so ask for it there. `src/info_receiver.cpp`.
    let dur = safe_timeout(timeout);
    if dur.is_zero() {
        if !ec.is_null() {
            *ec = LSL_TIMEOUT_ERROR;
        }
        return std::ptr::null_mut();
    }
    if let Some(i) = b.inlet.as_ref() {
        if i.is_lost() {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            return std::ptr::null_mut();
        }
        match i.fullinfo(dur) {
            Ok(full) => {
                if !ec.is_null() {
                    *ec = LSL_NO_ERROR;
                }
                InfoBox::new(full) as lsl_streaminfo
            }
            Err(e) => {
                if !ec.is_null() {
                    *ec = if i.is_lost()
                        || (is_connection_lost_err(&e) && (!b.recover || !b.info.is_recoverable()))
                    {
                        LSL_LOST_ERROR
                    } else {
                        LSL_TIMEOUT_ERROR
                    };
                }
                std::ptr::null_mut()
            }
        }
    } else {
        match labstream_net::read_fullinfo(&b.info, dur) {
            Ok(full) => {
                let info = match &b.selection {
                    Some(sel) => full.apply_selection(sel),
                    None => full,
                };
                if !ec.is_null() {
                    *ec = LSL_NO_ERROR;
                }
                InfoBox::new(info) as lsl_streaminfo
            }
            Err(e) => {
                if !ec.is_null() {
                    *ec = if is_connection_lost_err(&e) && (!b.recover || !b.info.is_recoverable())
                    {
                        LSL_LOST_ERROR
                    } else {
                        LSL_TIMEOUT_ERROR
                    };
                }
                std::ptr::null_mut()
            }
        }
    }
}

/// Choose the post-processing stages. SPEC.md 8.5.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_set_postprocessing(inlet: lsl_inlet, flags: u32) -> i32 {
    match (inlet as *mut InletBox).as_mut() {
        Some(b) => {
            b.postproc = flags;
            if let Some(i) = b.inlet.as_mut() {
                i.set_postprocessing(flags);
            }
            LSL_NO_ERROR
        }
        None => LSL_ARGUMENT_ERROR,
    }
}

unsafe fn time_correction_inner(
    inlet: lsl_inlet,
    timeout: c_double,
) -> Result<(f64, f64, f64), i32> {
    let b = match (inlet as *mut InletBox).as_ref() {
        Some(b) => b,
        None => return Err(LSL_ARGUMENT_ERROR),
    };
    let t = safe_timeout(timeout);
    match b.inlet.as_ref() {
        Some(i) => {
            // In liblsl, `src/time_receiver.cpp:72` reports `lsl_lost_error`
            // once the stream is lost.
            if i.is_lost() {
                return Err(LSL_LOST_ERROR);
            }
            match i.wait_for_time_correction_ex(t) {
                Some(m) => Ok(m),
                None => Err(if i.is_lost() {
                    LSL_LOST_ERROR
                } else {
                    LSL_TIMEOUT_ERROR
                }),
            }
        }
        None => {
            if t.is_zero() {
                return Err(LSL_TIMEOUT_ERROR);
            }
            match labstream_net::measure_time_correction(&b.info, t) {
                Some(m) => Ok(m),
                None => Err(LSL_TIMEOUT_ERROR),
            }
        }
    }
}

/// The measured offset between the two clocks. SPEC.md 3.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_time_correction(
    inlet: lsl_inlet,
    timeout: c_double,
    ec: *mut i32,
) -> c_double {
    match time_correction_inner(inlet, timeout) {
        Ok((offset, _, _)) => {
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            offset
        }
        Err(code) => {
            if !ec.is_null() {
                *ec = code;
            }
            0.0
        }
    }
}

/// True when the connection reset since the last call.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_was_clock_reset(inlet: lsl_inlet) -> i32 {
    match (inlet as *mut InletBox).as_ref() {
        Some(b) => b
            .inlet
            .as_ref()
            .map(|i| i.was_clock_reset() as i32)
            .unwrap_or(0),
        None => 0,
    }
}

/// How many samples never reached this inlet, since it opened.
///
/// This function is a labstream extension. liblsl has no function of this
/// name. The count comes from the `seq/1` numbers (`docs/extensions.md`).
/// The result is -1 when the count is unknown: the stream is not open, or
/// the source does not number its samples, for example a liblsl outlet.
///
/// # Safety
/// The handle must be null or have come from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_samples_lost(inlet: lsl_inlet) -> i64 {
    inlet_count(inlet, Inlet::samples_lost)
}

/// How many samples came again from the history of the source, since the
/// inlet opened.
///
/// This function is a labstream extension. liblsl has no function of this
/// name. The count comes from the `resume/1` feature (`docs/extensions.md`).
/// The result is -1 when the count is unknown: the stream is not open, or
/// the source keeps no history.
///
/// # Safety
/// The handle must be null or have come from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_samples_resent(inlet: lsl_inlet) -> i64 {
    inlet_count(inlet, Inlet::samples_resent)
}

/// A count of an open inlet, or -1 for unknown. A count above `i64::MAX`
/// stays at `i64::MAX`.
unsafe fn inlet_count(inlet: lsl_inlet, count: fn(&Inlet) -> Option<u64>) -> i64 {
    (inlet as *mut InletBox)
        .as_ref()
        .and_then(|b| b.inlet.as_ref())
        .and_then(count)
        .map_or(-1, |n| n.min(i64::MAX as u64) as i64)
}

/// How many samples wait for the application.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_samples_available(inlet: lsl_inlet) -> u32 {
    match (inlet as *mut InletBox).as_ref() {
        Some(b) => b
            .inlet
            .as_ref()
            .map(|i| i.samples_available() as u32)
            .unwrap_or(0),
        None => 0,
    }
}

/// Drop everything waiting and report how many went.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_inlet_flush(inlet: lsl_inlet) -> u32 {
    let b = match (inlet as *mut InletBox).as_mut() {
        Some(b) => b,
        None => return 0,
    };
    let mut n = 0usize;
    if let Some(i) = b.inlet.as_mut() {
        loop {
            b.scratch.clear();
            match i.pull_chunk_packed(&mut b.scratch, 4096, Duration::ZERO) {
                Ok(0) | Err(_) => break,
                Ok(got) => n += got,
            }
        }
    }
    n as u32
}

unsafe fn pull_packed_numeric<T>(
    inlet: lsl_inlet,
    buffer: *mut T,
    buffer_elements: c_int,
    format: Format,
    timeout: c_double,
    ec: *mut i32,
) -> c_double {
    if buffer.is_null() || buffer_elements < 0 {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    let b = match (inlet as *mut InletBox).as_mut() {
        Some(b) => b,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return 0.0;
        }
    };
    if b.info.format == Format::Undefined {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    if let Err(code) = b.ensure_open(timeout, true) {
        if !ec.is_null() {
            *ec = code;
        }
        return 0.0;
    }
    let chans = b.effective_channel_count();
    let cap = buffer_elements as usize;
    if cap < chans {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    let i = match b.inlet.as_mut() {
        Some(i) => i,
        None => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            return 0.0;
        }
    };
    let width = std::mem::size_of::<T>();
    let dst = std::slice::from_raw_parts_mut(buffer as *mut u8, cap * width);
    match i.pull_numeric_into(format, dst, safe_timeout(timeout)) {
        Ok(Some(ts)) => {
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            ts
        }
        Ok(None) => {
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            0.0
        }
        Err(_) => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            0.0
        }
    }
}

unsafe fn pull_typed(
    inlet: lsl_inlet,
    timeout: c_double,
    ec: *mut i32,
    mut store: impl FnMut(usize, &Value),
    capacity: usize,
) -> c_double {
    let b = match (inlet as *mut InletBox).as_mut() {
        Some(b) => b,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return 0.0;
        }
    };
    if b.info.format == Format::Undefined {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    // liblsl starts the reader on the first pull. `src/data_receiver.cpp:88`.
    if let Err(code) = b.ensure_open(timeout, true) {
        if !ec.is_null() {
            *ec = code;
        }
        return 0.0;
    }
    let chans = b.effective_channel_count();
    if capacity < chans {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    let i = match b.inlet.as_mut() {
        Some(i) => i,
        None => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            return 0.0;
        }
    };
    match i.pull(safe_timeout(timeout)) {
        Ok(Some(s)) => {
            for (k, v) in s.values.iter().enumerate().take(capacity) {
                store(k, v);
            }
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            s.timestamp
        }
        Ok(None) => {
            // liblsl reports a timeout by returning zero with no error.
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            0.0
        }
        Err(_) => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            0.0
        }
    }
}

macro_rules! pull_sample {
    ($name:ident, $ty:ty, $fmt:expr) => {
        /// Read one sample.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold `buffer_elements` values.
        #[no_mangle]
        pub unsafe extern "C" fn $name(
            inlet: lsl_inlet,
            buffer: *mut $ty,
            buffer_elements: c_int,
            timeout: c_double,
            ec: *mut i32,
        ) -> c_double {
            pull_packed_numeric(inlet, buffer, buffer_elements, $fmt, timeout, ec)
        }
    };
}

pull_sample!(lsl_pull_sample_f, f32, Format::Float32);
pull_sample!(lsl_pull_sample_d, f64, Format::Double64);
pull_sample!(lsl_pull_sample_i, i32, Format::Int32);
pull_sample!(lsl_pull_sample_s, i16, Format::Int16);
pull_sample!(lsl_pull_sample_c, c_char, Format::Int8);
pull_sample!(lsl_pull_sample_l, i64, Format::Int64);

/// Read one sample of strings. The caller frees each string.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold
/// `buffer_elements` pointers.
#[no_mangle]
pub unsafe extern "C" fn lsl_pull_sample_str(
    inlet: lsl_inlet,
    buffer: *mut *mut c_char,
    buffer_elements: c_int,
    timeout: c_double,
    ec: *mut i32,
) -> c_double {
    if buffer.is_null() || buffer_elements < 0 {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    let cap = buffer_elements as usize;
    // Clear every slot first. In liblsl, `src/lsl_inlet_c.cpp:131-140`
    // overwrites every channel slot.
    for k in 0..cap {
        *buffer.add(k) = std::ptr::null_mut();
    }
    pull_typed(
        inlet,
        timeout,
        ec,
        |k, v| {
            let ptr = match v {
                Value::Str(b) => out_bytes(b),
                other => out_bytes(&other.to_text_bytes()),
            };
            *buffer.add(k) = ptr;
        },
        cap,
    )
}

#[allow(clippy::too_many_arguments)]
unsafe fn pull_chunk_packed_numeric<T>(
    inlet: lsl_inlet,
    data: *mut T,
    stamps: *mut c_double,
    data_elements: c_ulong,
    stamp_elements: c_ulong,
    format: Format,
    timeout: c_double,
    ec: *mut i32,
) -> c_ulong {
    if data.is_null() {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0;
    }
    let b = match (inlet as *mut InletBox).as_mut() {
        Some(b) => b,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return 0;
        }
    };
    if b.info.format == Format::Undefined {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0;
    }
    if let Err(code) = b.ensure_open(timeout, true) {
        if !ec.is_null() {
            *ec = code;
        }
        return 0;
    }
    let chans = b.effective_channel_count();
    let i = match b.inlet.as_mut() {
        Some(i) => i,
        None => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            return 0;
        }
    };
    if chans == 0 {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0;
    }
    let room_samples = if stamps.is_null() {
        data_elements as usize / chans
    } else {
        (data_elements as usize / chans).min(stamp_elements as usize)
    };
    if room_samples == 0 {
        if !ec.is_null() {
            *ec = LSL_NO_ERROR;
        }
        return 0;
    }
    b.scratch.clear();
    let got = match i.pull_chunk_packed(&mut b.scratch, room_samples, safe_timeout(timeout)) {
        Ok(n) => n,
        Err(_) => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            return 0;
        }
    };
    let width = std::mem::size_of::<T>();
    let row_bytes = chans * width;
    let dst = data as *mut u8;
    for (idx, s) in b.scratch.iter().enumerate() {
        let dst_row = std::slice::from_raw_parts_mut(dst.add(idx * row_bytes), row_bytes);
        s.write_numeric_bytes(format, dst_row);
        if !stamps.is_null() {
            *stamps.add(idx) = s.timestamp;
        }
    }
    if !ec.is_null() {
        *ec = LSL_NO_ERROR;
    }
    (got * chans) as c_ulong
}

/// Read as many whole samples as the buffers hold.
///
/// Returns the number of **values** written, which is the sample count times
/// the channel count. liblsl returns the same number.
unsafe fn pull_chunk_typed(
    inlet: lsl_inlet,
    data_elements: c_ulong,
    stamp_elements: c_ulong,
    stamps: *mut c_double,
    timeout: c_double,
    ec: *mut i32,
    mut store: impl FnMut(usize, &Value),
) -> c_ulong {
    let b = match (inlet as *mut InletBox).as_mut() {
        Some(b) => b,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return 0;
        }
    };
    if b.info.format == Format::Undefined {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0;
    }
    // liblsl starts the reader on the first pull. `src/data_receiver.cpp:88`.
    if let Err(code) = b.ensure_open(timeout, true) {
        if !ec.is_null() {
            *ec = code;
        }
        return 0;
    }
    let chans = b.effective_channel_count();
    let i = match b.inlet.as_mut() {
        Some(i) => i,
        None => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            return 0;
        }
    };
    if chans == 0 {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0;
    }
    let room_samples = if stamps.is_null() {
        data_elements as usize / chans
    } else {
        (data_elements as usize / chans).min(stamp_elements as usize)
    };
    let mut written = 0usize;
    // The first sample waits for the timeout. Every later one is taken only if
    // it is already there, so a chunk read never waits once per sample.
    let mut wait = safe_timeout(timeout);
    while written < room_samples {
        match i.pull(wait) {
            Ok(Some(s)) => {
                for (k, v) in s.values.iter().enumerate().take(chans) {
                    store(written * chans + k, v);
                }
                if !stamps.is_null() {
                    *stamps.add(written) = s.timestamp;
                }
                written += 1;
                wait = Duration::from_millis(0);
            }
            Ok(None) => break,
            Err(_) => {
                if written > 0 {
                    break;
                }
                if !ec.is_null() {
                    *ec = LSL_LOST_ERROR;
                }
                return 0;
            }
        }
    }
    if !ec.is_null() {
        *ec = LSL_NO_ERROR;
    }
    (written * chans) as c_ulong
}

macro_rules! pull_chunk_numeric {
    ($name:ident, $ty:ty, $fmt:expr) => {
        /// Read several samples.
        ///
        /// # Safety
        /// The handle must have come from this library, and both buffers must
        /// hold the number of elements that the arguments name.
        #[no_mangle]
        pub unsafe extern "C" fn $name(
            inlet: lsl_inlet,
            data: *mut $ty,
            stamps: *mut c_double,
            data_elements: c_ulong,
            stamp_elements: c_ulong,
            timeout: c_double,
            ec: *mut i32,
        ) -> c_ulong {
            pull_chunk_packed_numeric(
                inlet,
                data,
                stamps,
                data_elements,
                stamp_elements,
                $fmt,
                timeout,
                ec,
            )
        }
    };
}

pull_chunk_numeric!(lsl_pull_chunk_f, f32, Format::Float32);
pull_chunk_numeric!(lsl_pull_chunk_d, f64, Format::Double64);
pull_chunk_numeric!(lsl_pull_chunk_i, i32, Format::Int32);
pull_chunk_numeric!(lsl_pull_chunk_s, i16, Format::Int16);
pull_chunk_numeric!(lsl_pull_chunk_c, c_char, Format::Int8);
pull_chunk_numeric!(lsl_pull_chunk_l, i64, Format::Int64);

/// Read several samples of strings.
///
/// The library allocates each returned string, and the caller frees it with
/// `lsl_destroy_string`. Every slot in `data` up to `data_elements` starts as
/// null. Callers such as `pylsl` reuse one pointer array across calls and pass
/// every non-null slot to `lsl_destroy_string`. In liblsl,
/// `src/lsl_inlet_c.cpp:234-243` overwrites every slot in `data_buffer`. A null
/// tail prevents a double free on reused buffers.
///
/// # Safety
/// The handle must come from this library, and both buffers must hold the
/// number of elements that the arguments name.
#[no_mangle]
pub unsafe extern "C" fn lsl_pull_chunk_str(
    inlet: lsl_inlet,
    data: *mut *mut c_char,
    stamps: *mut c_double,
    data_elements: c_ulong,
    stamp_elements: c_ulong,
    timeout: c_double,
    ec: *mut i32,
) -> c_ulong {
    if data.is_null() {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0;
    }
    for k in 0..data_elements as usize {
        *data.add(k) = std::ptr::null_mut();
    }
    pull_chunk_typed(
        inlet,
        data_elements,
        stamp_elements,
        stamps,
        timeout,
        ec,
        |k, v| {
            let ptr = match v {
                Value::Str(b) => out_bytes(b),
                other => out_bytes(&other.to_text_bytes()),
            };
            *data.add(k) = ptr;
        },
    )
}

/// Read several samples of strings, each with its own length.
///
/// The library allocates each string, and the caller frees it with
/// `lsl_destroy_string`. The length buffer is the only way to learn how long a
/// value is, because a string can hold a zero byte.
///
/// # Safety
/// The handle must have come from this library. Both buffers must hold
/// `data_elements` entries, and the timestamp buffer must hold
/// `stamp_elements`.
#[no_mangle]
pub unsafe extern "C" fn lsl_pull_chunk_buf(
    inlet: lsl_inlet,
    data: *mut *mut c_char,
    lengths: *mut u32,
    stamps: *mut c_double,
    data_elements: c_ulong,
    stamp_elements: c_ulong,
    timeout: c_double,
    ec: *mut i32,
) -> c_ulong {
    if data.is_null() || lengths.is_null() {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0;
    }
    // Clear every slot first. In liblsl, `src/lsl_inlet_c.cpp:263-273`
    // overwrites every slot in `data_buffer` and `lengths_buffer`. A null
    // tail prevents a double free on reused buffers.
    for k in 0..data_elements as usize {
        *data.add(k) = std::ptr::null_mut();
        *lengths.add(k) = 0;
    }
    pull_chunk_typed(
        inlet,
        data_elements,
        stamp_elements,
        stamps,
        timeout,
        ec,
        |k, v| {
            let bytes = v.to_text_bytes();
            *data.add(k) = out_bytes(&bytes);
            *lengths.add(k) = bytes.len() as u32;
        },
    )
}

// ---------------------------------------------------------------------------
// configuration
// ---------------------------------------------------------------------------

/// Point the library at a configuration file.
///
/// The file is read at the first call that needs a value from it, and never
/// again (`src/api_config.cpp:326`). A call after that moment has no effect.
/// The `LSLAPICFG` environment variable wins over this name
/// (`src/api_config.cpp:84`).
///
/// # Safety
/// The string must be zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_set_config_filename(name: *const c_char) {
    labstream_net::config::set_filename(&cstr(name));
}

/// Give the library a configuration as text.
///
/// The text wins over every file. liblsl uses it once and then drops it
/// (`src/api_config.cpp:57-70`).
///
/// # Safety
/// The string must be zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_set_config_content(content: *const c_char) {
    labstream_net::config::set_content(&cstr(content));
}

// ---------------------------------------------------------------------------
// the rest of the outlet and inlet surface
// ---------------------------------------------------------------------------
//
// liblsl exports a plain form and a timestamp form of every push call. Both
// forward to the form that also carries the pushthrough flag, with a timestamp
// of 0.0 and pushthrough on (`src/lsl_outlet_c.cpp:114-120`, and the default
// arguments at `src/stream_outlet_impl.h:122`). A timestamp of 0.0 means the
// current clock. SPEC.md 8.3.
//
// `lsl_cpp.h` reaches these plain names directly, so a C++ application cannot
// load a library that leaves them out.

/// Build the plain form and the timestamp form of one push call.
macro_rules! forward_sample {
    ($plain:ident, $stamped:ident, $target:ident, $ty:ty) => {
        /// Send one sample, timestamped now.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold one value for each channel.
        #[no_mangle]
        pub unsafe extern "C" fn $plain(out: lsl_outlet, data: *const $ty) -> i32 {
            $target(out, data, 0.0, 1)
        }

        /// Send one sample with a timestamp.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold one value for each channel.
        #[no_mangle]
        pub unsafe extern "C" fn $stamped(
            out: lsl_outlet,
            data: *const $ty,
            timestamp: c_double,
        ) -> i32 {
            $target(out, data, timestamp, 1)
        }
    };
}

forward_sample!(
    lsl_push_sample_f,
    lsl_push_sample_ft,
    lsl_push_sample_ftp,
    f32
);
forward_sample!(
    lsl_push_sample_d,
    lsl_push_sample_dt,
    lsl_push_sample_dtp,
    f64
);
forward_sample!(
    lsl_push_sample_i,
    lsl_push_sample_it,
    lsl_push_sample_itp,
    i32
);
forward_sample!(
    lsl_push_sample_s,
    lsl_push_sample_st,
    lsl_push_sample_stp,
    i16
);
forward_sample!(
    lsl_push_sample_l,
    lsl_push_sample_lt,
    lsl_push_sample_ltp,
    i64
);
forward_sample!(
    lsl_push_sample_c,
    lsl_push_sample_ct,
    lsl_push_sample_ctp,
    c_char
);
forward_sample!(
    lsl_push_sample_str,
    lsl_push_sample_strt,
    lsl_push_sample_strtp,
    *const c_char
);

/// Build the plain, timestamp, and timestamp-list forms of one chunk call.
macro_rules! forward_chunk {
    ($plain:ident, $stamped:ident, $each:ident, $tp:ident, $tnp:ident, $ty:ty) => {
        /// Send several samples, timestamped now.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold `data_elements` values.
        #[no_mangle]
        pub unsafe extern "C" fn $plain(
            out: lsl_outlet,
            data: *const $ty,
            data_elements: c_ulong,
        ) -> i32 {
            $tp(out, data, data_elements, 0.0, 1)
        }

        /// Send several samples that share one timestamp.
        ///
        /// # Safety
        /// The handle must have come from this library, and the buffer must
        /// hold `data_elements` values.
        #[no_mangle]
        pub unsafe extern "C" fn $stamped(
            out: lsl_outlet,
            data: *const $ty,
            data_elements: c_ulong,
            timestamp: c_double,
        ) -> i32 {
            $tp(out, data, data_elements, timestamp, 1)
        }

        /// Send several samples, each with its own timestamp.
        ///
        /// # Safety
        /// The handle must have come from this library, the data buffer must
        /// hold `data_elements` values, and the timestamp buffer must hold one
        /// value for each sample.
        #[no_mangle]
        pub unsafe extern "C" fn $each(
            out: lsl_outlet,
            data: *const $ty,
            data_elements: c_ulong,
            timestamps: *const c_double,
        ) -> i32 {
            $tnp(out, data, data_elements, timestamps, 1)
        }
    };
}

forward_chunk!(
    lsl_push_chunk_f,
    lsl_push_chunk_ft,
    lsl_push_chunk_ftn,
    lsl_push_chunk_ftp,
    lsl_push_chunk_ftnp,
    f32
);
forward_chunk!(
    lsl_push_chunk_d,
    lsl_push_chunk_dt,
    lsl_push_chunk_dtn,
    lsl_push_chunk_dtp,
    lsl_push_chunk_dtnp,
    f64
);
forward_chunk!(
    lsl_push_chunk_i,
    lsl_push_chunk_it,
    lsl_push_chunk_itn,
    lsl_push_chunk_itp,
    lsl_push_chunk_itnp,
    i32
);
forward_chunk!(
    lsl_push_chunk_s,
    lsl_push_chunk_st,
    lsl_push_chunk_stn,
    lsl_push_chunk_stp,
    lsl_push_chunk_stnp,
    i16
);
forward_chunk!(
    lsl_push_chunk_l,
    lsl_push_chunk_lt,
    lsl_push_chunk_ltn,
    lsl_push_chunk_ltp,
    lsl_push_chunk_ltnp,
    i64
);
forward_chunk!(
    lsl_push_chunk_c,
    lsl_push_chunk_ct,
    lsl_push_chunk_ctn,
    lsl_push_chunk_ctp,
    lsl_push_chunk_ctnp,
    c_char
);
forward_chunk!(
    lsl_push_chunk_str,
    lsl_push_chunk_strt,
    lsl_push_chunk_strtn,
    lsl_push_chunk_strtp,
    lsl_push_chunk_strtnp,
    *const c_char
);

// --- the untyped form --------------------------------------------------

/// Send one sample from a raw buffer.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold one
/// value of the stream format for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_vtp(
    out: lsl_outlet,
    data: *const c_void,
    timestamp: c_double,
    _pushthrough: c_int,
) -> i32 {
    let b = match (out as *mut OutletBox).as_ref() {
        Some(b) => b,
        None => return LSL_ARGUMENT_ERROR,
    };
    let width = match b.info.format.width() {
        Some(w) => w,
        None => return LSL_ARGUMENT_ERROR,
    };
    if data.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let t = if timestamp == 0.0 {
        labstream_net::clock()
    } else {
        timestamp
    };
    let byte_len = width * b.info.channel_count as usize;
    let raw = std::slice::from_raw_parts(data as *const u8, byte_len);
    b.outlet.push_packed(PackedSample::from_raw_bytes(
        t,
        b.info.format,
        Arc::from(raw),
    ));
    LSL_NO_ERROR
}

/// Send one sample from a raw buffer, timestamped now.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold one
/// value of the stream format for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_v(out: lsl_outlet, data: *const c_void) -> i32 {
    lsl_push_sample_vtp(out, data, 0.0, 1)
}

/// Send one sample from a raw buffer, with a timestamp.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold one
/// value of the stream format for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_vt(
    out: lsl_outlet,
    data: *const c_void,
    timestamp: c_double,
) -> i32 {
    lsl_push_sample_vtp(out, data, timestamp, 1)
}

/// Read one sample into a raw buffer.
///
/// # Safety
/// The handle must have come from this library, and the buffer must hold
/// `buffer_bytes` bytes.
#[no_mangle]
pub unsafe extern "C" fn lsl_pull_sample_v(
    inlet: lsl_inlet,
    buffer: *mut c_void,
    buffer_bytes: c_int,
    timeout: c_double,
    ec: *mut i32,
) -> c_double {
    let b = match (inlet as *mut InletBox).as_mut() {
        Some(b) => b,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return 0.0;
        }
    };
    let format = b.info.format;
    let width = match format.width() {
        Some(w) => w,
        None => {
            if !ec.is_null() {
                *ec = LSL_ARGUMENT_ERROR;
            }
            return 0.0;
        }
    };
    if buffer.is_null() || buffer_bytes < 0 {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    if let Err(code) = b.ensure_open(timeout, true) {
        if !ec.is_null() {
            *ec = code;
        }
        return 0.0;
    }
    let need = width * b.effective_channel_count();
    if (buffer_bytes as usize) < need {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    let i = match b.inlet.as_mut() {
        Some(i) => i,
        None => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            return 0.0;
        }
    };
    match i.pull_packed(safe_timeout(timeout)) {
        Ok(Some(s)) => {
            if let Some(bytes) = s.as_numeric_bytes(format) {
                let copy_bytes = bytes.len().min(need);
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer as *mut u8, copy_bytes);
            }
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            s.timestamp
        }
        Ok(None) => {
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            0.0
        }
        Err(_) => {
            if !ec.is_null() {
                *ec = LSL_LOST_ERROR;
            }
            0.0
        }
    }
}

// --- the length-prefixed string form ------------------------------------

/// Send one sample of strings, each with its own length.
///
/// This is the only way to send a string that holds a zero byte.
///
/// # Safety
/// The handle must have come from this library, and both buffers must hold one
/// entry for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_buftp(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
    timestamp: c_double,
    pushthrough: c_int,
) -> i32 {
    if data.is_null() || lengths.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    push_typed(out, |i| buf_value(data, lengths, i), timestamp, pushthrough)
}

/// Read one string value out of a data buffer and a length buffer.
///
/// # Safety
/// Both buffers must hold an entry at `index`, and the data entry must hold
/// the number of bytes that the length entry names.
unsafe fn buf_value(data: *const *const c_char, lengths: *const u32, index: usize) -> Value {
    let p = *data.add(index);
    let n = *lengths.add(index) as usize;
    if p.is_null() || n == 0 {
        return Value::Str(Vec::new());
    }
    Value::Str(std::slice::from_raw_parts(p as *const u8, n).to_vec())
}

/// Send one sample of strings with lengths, timestamped now.
///
/// # Safety
/// The handle must have come from this library, and both buffers must hold one
/// entry for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_buf(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
) -> i32 {
    lsl_push_sample_buftp(out, data, lengths, 0.0, 1)
}

/// Send one sample of strings with lengths, with a timestamp.
///
/// # Safety
/// The handle must have come from this library, and both buffers must hold one
/// entry for each channel.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_sample_buft(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
    timestamp: c_double,
) -> i32 {
    lsl_push_sample_buftp(out, data, lengths, timestamp, 1)
}

/// Send several samples of strings with lengths, sharing one timestamp.
///
/// # Safety
/// The handle must have come from this library, and both buffers must hold
/// `data_elements` entries.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_chunk_buftp(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
    data_elements: c_ulong,
    timestamp: c_double,
    pushthrough: c_int,
) -> i32 {
    if data_elements > 0 && (data.is_null() || lengths.is_null()) {
        return LSL_ARGUMENT_ERROR;
    }
    push_chunk_typed(
        out,
        data_elements,
        |i| buf_value(data, lengths, i),
        timestamp,
        pushthrough,
    )
}

/// Send several samples of strings with lengths, each with its own timestamp.
///
/// # Safety
/// The handle must have come from this library, both buffers must hold
/// `data_elements` entries, and the timestamp buffer must hold one value for
/// each sample.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_chunk_buftnp(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
    data_elements: c_ulong,
    timestamps: *const c_double,
    pushthrough: c_int,
) -> i32 {
    if data_elements > 0 && (data.is_null() || lengths.is_null()) {
        return LSL_ARGUMENT_ERROR;
    }
    push_chunk_stamped(
        out,
        data_elements,
        |i| buf_value(data, lengths, i),
        timestamps,
        pushthrough,
    )
}

/// Send several samples of strings with lengths, timestamped now.
///
/// # Safety
/// The handle must have come from this library, and both buffers must hold
/// `data_elements` entries.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_chunk_buf(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
    data_elements: c_ulong,
) -> i32 {
    lsl_push_chunk_buftp(out, data, lengths, data_elements, 0.0, 1)
}

/// Send several samples of strings with lengths, sharing one timestamp.
///
/// # Safety
/// The handle must have come from this library, and both buffers must hold
/// `data_elements` entries.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_chunk_buft(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
    data_elements: c_ulong,
    timestamp: c_double,
) -> i32 {
    lsl_push_chunk_buftp(out, data, lengths, data_elements, timestamp, 1)
}

/// Send several samples of strings with lengths, each with its own timestamp.
///
/// # Safety
/// The handle must have come from this library, both buffers must hold
/// `data_elements` entries, and the timestamp buffer must hold one value for
/// each sample.
#[no_mangle]
pub unsafe extern "C" fn lsl_push_chunk_buftn(
    out: lsl_outlet,
    data: *const *const c_char,
    lengths: *const u32,
    data_elements: c_ulong,
    timestamps: *const c_double,
) -> i32 {
    lsl_push_chunk_buftnp(out, data, lengths, data_elements, timestamps, 1)
}

/// Read one sample of strings, with a length for each one.
///
/// The library allocates each string. The caller frees it with
/// `lsl_destroy_string`. liblsl copies the bytes with no zero terminator
/// (`src/lsl_inlet_c.cpp:157-160`), so the length buffer is the only way to
/// know how long a value is.
///
/// # Safety
/// The handle must have come from this library, and both buffers must hold
/// `buffer_elements` entries.
#[no_mangle]
pub unsafe extern "C" fn lsl_pull_sample_buf(
    inlet: lsl_inlet,
    buffer: *mut *mut c_char,
    buffer_lengths: *mut u32,
    buffer_elements: c_int,
    timeout: c_double,
    ec: *mut i32,
) -> c_double {
    if buffer.is_null() || buffer_lengths.is_null() || buffer_elements < 0 {
        if !ec.is_null() {
            *ec = LSL_ARGUMENT_ERROR;
        }
        return 0.0;
    }
    let room = buffer_elements as usize;
    // Clear every slot first. In liblsl, `src/lsl_inlet_c.cpp:157-166`
    // overwrites every channel slot.
    for k in 0..room {
        *buffer.add(k) = std::ptr::null_mut();
        *buffer_lengths.add(k) = 0;
    }
    pull_typed(
        inlet,
        timeout,
        ec,
        |k, v| {
            let bytes = v.to_text_bytes();
            // liblsl copies the bytes with no terminator and reports the
            // length beside them. One is added here as well, so a caller that
            // treats the result as a C string still reads something valid.
            *buffer.add(k) = out_bytes(&bytes);
            *buffer_lengths.add(k) = bytes.len() as u32;
        },
        room,
    )
}

// --- the rest of the description and the inlet --------------------------

/// The text of the last error on this thread.
///
/// **liblsl always returns an empty string here.** `src/common.cpp:57` declares
/// a buffer of zeros inside the function and returns it, and nothing in the
/// library writes to that buffer. An implementation that returned a real
/// message would not match.
#[no_mangle]
pub extern "C" fn lsl_last_error() -> *const c_char {
    EMPTY_CSTR
}

/// Build a description from a document.
///
/// A document that the reader refuses leaves a blank description whose name
/// holds the reason. SPEC.md 12.5.
///
/// # Safety
/// The string must be zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_streaminfo_from_xml(xml: *const c_char) -> lsl_streaminfo {
    let text = cstr(xml);
    match StreamInfo::from_fullinfo_xml(&text) {
        Ok(info) => InfoBox::new(info) as lsl_streaminfo,
        Err(reason) => {
            let mut blank = StreamInfo::new("", "", 0, Format::Undefined, 0.0);
            blank.version = 0;
            blank.hostname = String::new();
            blank.name = format!("(invalid: {reason})");
            InfoBox::new(blank) as lsl_streaminfo
        }
    }
}

/// Test a query against a description.
///
/// This covers the subset that a resolver builds, and no more. A query outside
/// the subset returns false. SPEC.md 2.4.
///
/// # Safety
/// The handle must have come from this library, and the string must be
/// zero-terminated.
#[no_mangle]
pub unsafe extern "C" fn lsl_stream_info_matches_query(
    info: lsl_streaminfo,
    query: *const c_char,
) -> i32 {
    match (info as *mut InfoBox).as_mut() {
        Some(b) => {
            b.sync();
            b.info.matches(&cstr(query)) as i32
        }
        None => 0,
    }
}

/// Give the description a new instance identifier and return it.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_reset_uid(info: lsl_streaminfo) -> *const c_char {
    match (info as *mut InfoBox).as_mut() {
        Some(b) => {
            b.info.uid = labstream_net::make_uid();
            b.c_uid = to_cstring(&b.info.uid);
            b.sync();
            b.c_uid.as_ptr()
        }
        None => EMPTY_CSTR,
    }
}

/// Set the half-time of the smoothing filter, in seconds.
///
/// liblsl tests nothing here. `src/time_postprocessor.h:63` assigns the value
/// as it stands, and `src/lsl_inlet_c.cpp:298` always reports no error. A
/// value of zero or below is therefore accepted. Nothing on the wire carries
/// this number.
///
/// # Safety
/// The handle must have come from this library.
#[no_mangle]
pub unsafe extern "C" fn lsl_smoothing_halftime(inlet: lsl_inlet, value: f32) -> i32 {
    match (inlet as *mut InletBox).as_mut() {
        Some(b) => {
            b.halftime = value;
            if let Some(i) = b.inlet.as_mut() {
                i.set_smoothing_halftime(value);
            }
            LSL_NO_ERROR
        }
        None => LSL_ARGUMENT_ERROR,
    }
}

/// The clock offset, with the remote clock reading and the uncertainty.
///
/// # Safety
/// The handle must have come from this library. Each output pointer must be
/// null or hold room for one value.
#[no_mangle]
pub unsafe extern "C" fn lsl_time_correction_ex(
    inlet: lsl_inlet,
    remote_time: *mut c_double,
    uncertainty: *mut c_double,
    timeout: c_double,
    ec: *mut i32,
) -> c_double {
    match time_correction_inner(inlet, timeout) {
        Ok((offset, remote, unc)) => {
            if !remote_time.is_null() {
                *remote_time = remote;
            }
            if !uncertainty.is_null() {
                *uncertainty = unc;
            }
            if !ec.is_null() {
                *ec = LSL_NO_ERROR;
            }
            offset
        }
        Err(code) => {
            if !remote_time.is_null() {
                *remote_time = 0.0;
            }
            if !uncertainty.is_null() {
                *uncertainty = 0.0;
            }
            if !ec.is_null() {
                *ec = code;
            }
            0.0
        }
    }
}

/// Gap kind for samples lost on the outlet or network (`GapKind::Lost`).
pub const LABSTREAM_GAP_LOST: i32 = 0;
/// Gap kind for samples dropped in the local inlet queue (`GapKind::Dropped`).
pub const LABSTREAM_GAP_DROPPED: i32 = 1;

/// Snapshot of the health of an inlet, for the C ABI (`docs/health.md`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct labstream_inlet_health {
    /// Measured arrival latency in seconds, or `NaN` when unknown.
    pub latency: f64,
    /// Round-trip time of the latest clock offset estimate in seconds, or `NaN`
    /// when unknown.
    pub clock_uncertainty: f64,
    /// Samples never delivered (`seq/1`), or `-1` when unknown.
    pub lost: i64,
    /// Samples dropped by this inlet's local buffer.
    pub dropped: u64,
    /// Samples delivered from the `resume/1` history, or `-1` when unknown.
    pub resent: i64,
    /// Number of times the connection was rebuilt.
    pub recoveries: u64,
    /// Samples currently waiting in the inlet buffer.
    pub buffered: u64,
    /// Capacity of the inlet buffer, in samples.
    pub buffer_capacity: u64,
    /// Number of gaps currently recorded on this inlet.
    pub gap_count: u64,
    /// `1` while connected, `0` otherwise.
    pub connected: i32,
    /// `1` while samples arrive over UDP (`dgram/1`), `0` otherwise.
    pub on_udp: i32,
}

/// One missing interval in a stream, for the C ABI (`docs/health.md`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct labstream_gap {
    /// Timestamp at the start of the gap.
    pub start: f64,
    /// Timestamp of the first sample after the gap.
    pub end: f64,
    /// Number of missing samples in the gap.
    pub count: u64,
    /// [`LABSTREAM_GAP_LOST`] or [`LABSTREAM_GAP_DROPPED`].
    pub kind: i32,
}

/// Snapshot of one consumer queue on an outlet, for the C ABI (`docs/health.md`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct labstream_consumer_health {
    /// Monotonic identifier assigned when the consumer connected.
    pub id: u64,
    /// Samples currently waiting in this consumer's queue.
    pub fill: u64,
    /// Maximum capacity of this consumer's queue, in samples.
    pub capacity: u64,
    /// Samples dropped from this consumer's queue.
    pub dropped: u64,
}

fn gap_to_c(g: labstream_net::Gap) -> labstream_gap {
    labstream_gap {
        start: g.start,
        end: g.end,
        count: g.count,
        kind: match g.kind {
            labstream_net::GapKind::Lost => LABSTREAM_GAP_LOST,
            labstream_net::GapKind::Dropped => LABSTREAM_GAP_DROPPED,
        },
    }
}

/// Fill `out` with the health snapshot of `inlet`.
///
/// Returns `LSL_NO_ERROR` on success, or `LSL_ARGUMENT_ERROR` when `inlet` or
/// `out` is null. When the inlet has not opened its stream yet, unknown floats
/// are `NaN`, unknown counts are `-1`, and `connected` is `0`.
///
/// # Safety
/// `inlet` must be a valid handle from this library and `out` must point to
/// writable storage for one `labstream_inlet_health`.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_health(
    inlet: lsl_inlet,
    out: *mut labstream_inlet_health,
) -> i32 {
    if out.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return LSL_ARGUMENT_ERROR;
    };
    let value = match b.inlet.as_ref() {
        Some(i) => {
            let h = i.health();
            labstream_inlet_health {
                latency: h.latency.unwrap_or(f64::NAN),
                clock_uncertainty: h.clock_uncertainty.unwrap_or(f64::NAN),
                lost: h.lost.map_or(-1, |n| n as i64),
                dropped: h.dropped,
                resent: h.resent.map_or(-1, |n| n as i64),
                recoveries: h.recoveries,
                buffered: h.buffered as u64,
                buffer_capacity: h.buffer_capacity as u64,
                gap_count: h.gap_count as u64,
                connected: i32::from(h.connected),
                on_udp: i32::from(h.on_udp),
            }
        }
        None => labstream_inlet_health {
            latency: f64::NAN,
            clock_uncertainty: f64::NAN,
            lost: -1,
            dropped: 0,
            resent: -1,
            recoveries: 0,
            buffered: 0,
            buffer_capacity: b.buffer_samples.max(0) as u64,
            gap_count: 0,
            connected: 0,
            on_udp: 0,
        },
    };
    *out = value;
    LSL_NO_ERROR
}

/// Copy recorded gaps from `inlet` into `out` (up to `max_gaps`).
///
/// Pass null for `out` to query the total number of recorded gaps without
/// copying. Returns the count written (or total count when `out` is null), or
/// `LSL_ARGUMENT_ERROR` when `inlet` is null.
///
/// # Safety
/// `inlet` must be a valid handle from this library. If `out` is non-null, it
/// must hold room for `max_gaps` entries.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_gaps(
    inlet: lsl_inlet,
    out: *mut labstream_gap,
    max_gaps: u32,
) -> i32 {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return LSL_ARGUMENT_ERROR;
    };
    let Some(i) = b.inlet.as_ref() else {
        return 0;
    };
    let gaps = i.gaps();
    if out.is_null() {
        return gaps.len().min(i32::MAX as usize) as i32;
    }
    let n = gaps.len().min(max_gaps as usize);
    for (k, g) in gaps.into_iter().take(n).enumerate() {
        *out.add(k) = gap_to_c(g);
    }
    n as i32
}

/// Drain finalized gaps from `inlet` into `out` (up to `max_gaps`).
///
/// Returns the count written, or `LSL_ARGUMENT_ERROR` when `inlet` or `out` is
/// null.
///
/// # Safety
/// `inlet` must be a valid handle from this library and `out` must hold room
/// for `max_gaps` entries.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_take_gaps(
    inlet: lsl_inlet,
    out: *mut labstream_gap,
    max_gaps: u32,
) -> i32 {
    if out.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return LSL_ARGUMENT_ERROR;
    };
    let Some(i) = b.inlet.as_ref() else {
        return 0;
    };
    let gaps = i.take_gaps_up_to(max_gaps as usize);
    let n = gaps.len().min(max_gaps as usize);
    for (k, g) in gaps.into_iter().take(n).enumerate() {
        *out.add(k) = gap_to_c(g);
    }
    n as i32
}

/// Copy consumer queue health snapshots from `outlet` into `out` (up to
/// `max_consumers`).
///
/// Pass null for `out` to query the number of connected consumers without
/// copying. Returns the count written (or total consumer count when `out` is
/// null), or `LSL_ARGUMENT_ERROR` when `outlet` is null.
///
/// # Safety
/// `outlet` must be a valid handle from this library. If `out` is non-null, it
/// must hold room for `max_consumers` entries.
#[no_mangle]
pub unsafe extern "C" fn labstream_outlet_consumers(
    outlet: lsl_outlet,
    out: *mut labstream_consumer_health,
    max_consumers: u32,
) -> i32 {
    let Some(b) = (outlet as *mut OutletBox).as_ref() else {
        return LSL_ARGUMENT_ERROR;
    };
    let health = b.outlet.health();
    if out.is_null() {
        return health.consumers.len().min(i32::MAX as usize) as i32;
    }
    let n = health.consumers.len().min(max_consumers as usize);
    for (k, c) in health.consumers.into_iter().take(n).enumerate() {
        *out.add(k) = labstream_consumer_health {
            id: c.id,
            fill: c.fill as u64,
            capacity: c.capacity as u64,
            dropped: c.dropped,
        };
    }
    n as i32
}

/// Bytes currently held by the `resume` history of `outlet` in RAM.
///
/// Returns `-1` when `outlet` is null.
///
/// # Safety
/// `outlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_outlet_history_ram_bytes(outlet: lsl_outlet) -> i64 {
    let Some(b) = (outlet as *mut OutletBox).as_ref() else {
        return -1;
    };
    b.outlet.history_ram_bytes().min(i64::MAX as usize) as i64
}

/// Bytes currently held by the `resume` history of `outlet` on disk
/// (`labstream.ResumeDisk`, `docs/roadmap.md`, step 3).
///
/// Returns `-1` when `outlet` is null, or `0` when disk spooling is off or
/// has not spilled yet.
///
/// # Safety
/// `outlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_outlet_history_disk_bytes(outlet: lsl_outlet) -> i64 {
    let Some(b) = (outlet as *mut OutletBox).as_ref() else {
        return -1;
    };
    b.outlet.history_disk_bytes().min(i64::MAX as u64) as i64
}

/// True (`1`) when `inlet` is actively receiving samples over shared memory
/// (`shm/1`, `docs/roadmap.md`, step 9), or `0` otherwise.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_on_shm(inlet: lsl_inlet) -> i32 {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return 0;
    };
    b.inlet.as_ref().map_or(0, |i| i32::from(i.on_shm()))
}

/// True (`1`) when `inlet` negotiated lossless wire compression (`comp/1`,
/// `docs/roadmap.md`, step 7), or `0` otherwise.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_compressed(inlet: lsl_inlet) -> i32 {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return 0;
    };
    b.inlet.as_ref().map_or(0, |i| i32::from(i.is_compressed()))
}

/// Observed wire-to-raw byte ratio (`wire_bytes / raw_bytes`) for a `comp/1`
/// inlet, or `NaN` when compression is inactive or no samples have arrived.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_compression_ratio(inlet: lsl_inlet) -> c_double {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return f64::NAN;
    };
    b.inlet
        .as_ref()
        .and_then(|i| i.compression_ratio())
        .unwrap_or(f64::NAN)
}

/// Opt-in post-processing flag for the linear offset-and-drift clock model
/// (`docs/roadmap.md`, step 17). Pass to `lsl_set_postprocessing`.
pub const LABSTREAM_POST_DRIFT: u32 = 16;

/// Opt-in post-processing flag for device-delay subtraction
/// (`docs/roadmap.md`, step 15). Pass to `lsl_set_postprocessing`.
pub const LABSTREAM_POST_DEVICE_DELAY: u32 = 32;

/// Estimated relative clock drift (`d(offset)/d(t_local)` in s/s) for `inlet`
/// (`docs/roadmap.md`, step 17), or `NaN` before the first time-sync burst.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_clock_drift(inlet: lsl_inlet) -> c_double {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return f64::NAN;
    };
    b.inlet
        .as_ref()
        .and_then(|i| i.clock_drift())
        .unwrap_or(f64::NAN)
}

/// Smooth offset `local - remote` evaluated for `remote_ts` using the opt-in
/// drift clock (`docs/roadmap.md`, step 17), or `NaN` before the first burst.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_smooth_time_correction(
    inlet: lsl_inlet,
    remote_ts: c_double,
) -> c_double {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return f64::NAN;
    };
    b.inlet
        .as_ref()
        .and_then(|i| i.smooth_time_correction(remote_ts))
        .unwrap_or(f64::NAN)
}

/// Store a calibrated device delay (and optional RMS jitter; pass `NaN` to
/// omit) in `<desc><synchronization><offset_mean>` (`docs/roadmap.md`,
/// step 15).
///
/// # Safety
/// `info` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_streaminfo_set_device_delay(
    info: lsl_streaminfo,
    delay_s: c_double,
    rms_s: c_double,
) -> i32 {
    let Some(b) = (info as *mut InfoBox).as_mut() else {
        return LSL_ARGUMENT_ERROR;
    };
    if !delay_s.is_finite() {
        return LSL_ARGUMENT_ERROR;
    }
    let desc = lsl_get_desc(info);
    // Remove any existing `<synchronization>` child from the authoritative tree.
    let sync_name = b"synchronization\0".as_ptr() as *const c_char;
    while !lsl_child(desc, sync_name).is_null() {
        lsl_remove_child_n(desc, sync_name);
    }
    let sync = lsl_append_child(desc, sync_name);
    if let Ok(mean_c) = CString::new(format!("{delay_s:.6}")) {
        lsl_append_child_value(
            sync,
            b"offset_mean\0".as_ptr() as *const c_char,
            mean_c.as_ptr(),
        );
    }
    if rms_s.is_finite() {
        if let Ok(rms_c) = CString::new(format!("{rms_s:.6}")) {
            lsl_append_child_value(
                sync,
                b"offset_rms\0".as_ptr() as *const c_char,
                rms_c.as_ptr(),
            );
        }
    }
    b.sync();
    LSL_NO_ERROR
}

/// Read the calibrated device delay (in seconds) from
/// `<desc><synchronization><offset_mean>`, or `NaN` if absent.
///
/// # Safety
/// `info` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_streaminfo_device_delay(info: lsl_streaminfo) -> c_double {
    let Some(b) = (info as *mut InfoBox).as_mut() else {
        return f64::NAN;
    };
    b.sync();
    b.info.device_delay().unwrap_or(f64::NAN)
}

/// Set an explicit calibrated device delay (in seconds) on `inlet`, subtracted
/// when `LABSTREAM_POST_DEVICE_DELAY` is enabled (`docs/roadmap.md`, step 15).
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_set_device_delay(
    inlet: lsl_inlet,
    delay_s: c_double,
) -> i32 {
    let Some(b) = (inlet as *mut InletBox).as_mut() else {
        return LSL_ARGUMENT_ERROR;
    };
    if !delay_s.is_finite() {
        return LSL_ARGUMENT_ERROR;
    }
    b.device_delay = Some(delay_s);
    if let Some(i) = b.inlet.as_mut() {
        i.set_device_delay(delay_s);
    }
    LSL_NO_ERROR
}

/// Return the device delay (in seconds) configured on `inlet`, or `0.0` when
/// unset.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_device_delay(inlet: lsl_inlet) -> c_double {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return 0.0;
    };
    b.inlet
        .as_ref()
        .map_or(b.device_delay.unwrap_or(0.0), |i| i.device_delay())
}

/// Emit a live metadata update (`key`, `value`, `timestamp`; `0.0` uses local
/// clock) to all connected `meta/1` consumers (`docs/roadmap.md`, step 16).
///
/// # Safety
/// `outlet` must be a valid handle from this library, and `key` and `value`
/// must be valid null-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn labstream_outlet_push_metadata(
    outlet: lsl_outlet,
    key: *const c_char,
    value: *const c_char,
    timestamp: c_double,
) -> i32 {
    let Some(b) = (outlet as *mut OutletBox).as_ref() else {
        return LSL_ARGUMENT_ERROR;
    };
    if key.is_null() || value.is_null() {
        return LSL_ARGUMENT_ERROR;
    }
    let Ok(k) = CStr::from_ptr(key).to_str() else {
        return LSL_ARGUMENT_ERROR;
    };
    let Ok(v) = CStr::from_ptr(value).to_str() else {
        return LSL_ARGUMENT_ERROR;
    };
    b.outlet.push_metadata_at(k, v, timestamp);
    LSL_NO_ERROR
}

/// Return `1` when `inlet` negotiated `meta/1` live metadata, or `0` otherwise.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_has_live_metadata(inlet: lsl_inlet) -> i32 {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return 0;
    };
    i32::from(b.inlet.as_ref().is_some_and(|i| i.has_live_metadata()))
}

/// Return the number of pending unread live metadata updates on `inlet`, or
/// `-1` if `inlet` is null or not open.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_metadata_count(inlet: lsl_inlet) -> i64 {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return -1;
    };
    b.inlet
        .as_ref()
        .map_or(-1, |i| i.pending_metadata_count() as i64)
}

/// Pop the oldest pending live metadata update from `inlet`.
///
/// Returns `1` when an update was written into the output buffers, `0` when no
/// update is pending, or a negative LSL error code on invalid arguments.
/// `key_buf` and `val_buf` are null-terminated (truncated if smaller than the
/// string + NUL). `timestamp_out` and `seq_out` may be null.
///
/// # Safety
/// `inlet` must be a valid handle from this library. Non-null output buffers
/// must be writable for `key_buf_len` / `val_buf_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_pull_metadata(
    inlet: lsl_inlet,
    key_buf: *mut c_char,
    key_buf_len: u32,
    val_buf: *mut c_char,
    val_buf_len: u32,
    timestamp_out: *mut c_double,
    seq_out: *mut u64,
) -> i32 {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return LSL_ARGUMENT_ERROR;
    };
    let Some(i) = b.inlet.as_ref() else {
        return 0;
    };
    let Some(upd) = i.pull_metadata_one() else {
        return 0;
    };
    let copy_cstr = |src: &str, dst: *mut c_char, cap: u32| {
        if dst.is_null() || cap == 0 {
            return;
        }
        let max_copy = (cap as usize - 1).min(src.len());
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst as *mut u8, max_copy);
        *dst.add(max_copy) = 0;
    };
    copy_cstr(&upd.key, key_buf, key_buf_len);
    copy_cstr(&upd.value, val_buf, val_buf_len);
    if !timestamp_out.is_null() {
        *timestamp_out = upd.timestamp;
    }
    if !seq_out.is_null() {
        *seq_out = upd.seq;
    }
    1
}

/// True (`1`) when `info` describes a stream published by a `labstream` relay,
/// or `0` otherwise (`docs/roadmap.md`, step 4).
///
/// # Safety
/// `info` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_streaminfo_is_relayed(info: lsl_streaminfo) -> i32 {
    let Some(b) = (info as *mut InfoBox).as_mut() else {
        return 0;
    };
    b.sync();
    i32::from(labstream_net::relay::is_relayed(&b.info))
}

/// Opaque handle to a running opt-in WebSocket bridge (`docs/roadmap.md`, step 13).
#[allow(non_camel_case_types)]
pub type labstream_ws_bridge = *mut c_void;

/// Start an opt-in WebSocket bridge (`docs/roadmap.md`, step 13).
///
/// - `bind_addr`: socket address such as `"127.0.0.1:8765"` (null defaults to `"127.0.0.1:8765"`).
/// - `allow_csv`: optional comma-separated non-loopback peer IPs or `"*"` (null = loopback only).
/// - `session_id`: optional LSL session identifier (null = active configuration).
///
/// Returns null on invalid arguments or bind error. Free with
/// [`labstream_ws_bridge_stop`].
///
/// # Safety
/// Any non-null pointer must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn labstream_ws_bridge_start(
    bind_addr: *const c_char,
    allow_csv: *const c_char,
    session_id: *const c_char,
) -> labstream_ws_bridge {
    let mut opts = labstream_net::ws::WsOptions::default();
    if !bind_addr.is_null() {
        let Ok(s) = CStr::from_ptr(bind_addr).to_str() else {
            return std::ptr::null_mut();
        };
        let Ok(addr) = s.parse() else {
            return std::ptr::null_mut();
        };
        opts.bind = addr;
    }
    if !allow_csv.is_null() {
        let Ok(s) = CStr::from_ptr(allow_csv).to_str() else {
            return std::ptr::null_mut();
        };
        for item in s.split(',') {
            let t = item.trim();
            if t.is_empty() {
                continue;
            }
            if t == "*" {
                opts.allow_any = true;
            } else if let Ok(ip) = t.parse() {
                opts.allowed_peers.push(ip);
            } else {
                return std::ptr::null_mut();
            }
        }
    }
    if !session_id.is_null() {
        let Ok(s) = CStr::from_ptr(session_id).to_str() else {
            return std::ptr::null_mut();
        };
        if !s.is_empty() {
            opts.session_id = Some(s.to_string());
        }
    }
    match labstream_net::ws::WsBridge::start(opts) {
        Ok(b) => Box::into_raw(Box::new(b)) as labstream_ws_bridge,
        Err(_) => std::ptr::null_mut(),
    }
}

/// Return the bound TCP port of a running WebSocket bridge, or `0` if null.
///
/// # Safety
/// `bridge` must be null or a valid handle from [`labstream_ws_bridge_start`].
#[no_mangle]
pub unsafe extern "C" fn labstream_ws_bridge_port(bridge: labstream_ws_bridge) -> u16 {
    let Some(b) = (bridge as *const labstream_net::ws::WsBridge).as_ref() else {
        return 0;
    };
    b.local_addr().port()
}

/// Stop and destroy a WebSocket bridge returned by [`labstream_ws_bridge_start`].
///
/// # Safety
/// `bridge` must be null or a valid handle that has not yet been stopped.
#[no_mangle]
pub unsafe extern "C" fn labstream_ws_bridge_stop(bridge: labstream_ws_bridge) {
    if !bridge.is_null() {
        drop(Box::from_raw(bridge as *mut labstream_net::ws::WsBridge));
    }
}

/// Configure process-wide opt-in transport encryption (`enc/1`,
/// `docs/roadmap.md`, step 14).
///
/// - `enabled < 0`: clear runtime override and revert to `lsl_api.cfg`.
/// - `enabled == 0`: disable encryption (default).
/// - `enabled > 0`: enable `enc/1` negotiation.
/// - `required != 0`: refuse any plaintext peer with an error.
/// - `psk`: optional null-terminated UTF-8 pre-shared key (null or empty for
///   ephemeral key exchange only).
///
/// # Safety
/// If `psk` is non-null, it must be a valid null-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn labstream_set_encryption(
    enabled: i32,
    required: i32,
    psk: *const c_char,
) -> i32 {
    if enabled < 0 {
        labstream_net::enc::set_runtime_policy(None);
        return LSL_NO_ERROR;
    }
    let key = if psk.is_null() {
        None
    } else {
        match CStr::from_ptr(psk).to_str() {
            Ok(s) if !s.is_empty() => Some(s.to_string()),
            Ok(_) => None,
            Err(_) => return LSL_ARGUMENT_ERROR,
        }
    };
    labstream_net::enc::set_runtime_policy(Some(labstream_net::enc::EncryptionPolicy {
        enabled: enabled > 0 || required != 0,
        required: required != 0,
        psk: key,
    }));
    LSL_NO_ERROR
}

/// Return `1` when `inlet` is using `enc/1` transport encryption, or `0`
/// otherwise.
///
/// # Safety
/// `inlet` must be null or a valid handle from this library.
#[no_mangle]
pub unsafe extern "C" fn labstream_inlet_encrypted(inlet: lsl_inlet) -> i32 {
    let Some(b) = (inlet as *mut InletBox).as_ref() else {
        return 0;
    };
    i32::from(b.inlet.as_ref().is_some_and(|i| i.is_encrypted()))
}

/// Opaque handle to a real-time multi-stream [`labstream_net::SyncGroup`]
/// (`docs/roadmap.md`, step 18).
#[allow(non_camel_case_types)]
pub type labstream_sync_group = *mut c_void;

/// Create a [`labstream_sync_group`] from `count` resolved stream infos,
/// opening one recovering inlet per stream and resampling them onto a common
/// monotonic grid at `output_rate` Hz.
///
/// - `half_width`: sinc kernel half-width in source samples (`0` uses default `16`).
/// - `auto_postprocess`: non-zero enables `CLOCKSYNC | DRIFT | DEVICE_DELAY` on each inlet.
/// - `timeout`: open timeout per stream in seconds.
///
/// Returns null on invalid arguments or connection failure. Free with
/// [`labstream_sync_destroy`].
///
/// # Safety
/// `infos` must point to `count` valid [`lsl_streaminfo`] handles.
#[no_mangle]
pub unsafe extern "C" fn labstream_sync_create(
    infos: *const lsl_streaminfo,
    count: u32,
    output_rate: c_double,
    half_width: u32,
    auto_postprocess: i32,
    timeout: c_double,
) -> labstream_sync_group {
    if infos.is_null() || count == 0 || !output_rate.is_finite() || output_rate <= 0.0 {
        return std::ptr::null_mut();
    }
    let dur = safe_timeout(timeout).max(Duration::from_millis(100));
    let mut inlets = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let info_ptr = *infos.add(i);
        let Some(b) = (info_ptr as *mut InfoBox).as_mut() else {
            return std::ptr::null_mut();
        };
        b.sync();
        match labstream_net::Inlet::open_recovering(&b.info, dur, 4096) {
            Ok(inlet) => inlets.push(inlet),
            Err(_) => return std::ptr::null_mut(),
        }
    }
    let mut cfg = labstream_net::SyncConfig::new(output_rate);
    if half_width >= 2 {
        cfg.half_width = half_width as usize;
    }
    cfg.auto_postprocess = auto_postprocess != 0;
    match labstream_net::SyncGroup::new(inlets, cfg) {
        Ok(group) => Box::into_raw(Box::new(group)) as labstream_sync_group,
        Err(_) => std::ptr::null_mut(),
    }
}

/// Return the total concatenated channel count of a [`labstream_sync_group`].
///
/// # Safety
/// `sync` must be null or a valid handle from [`labstream_sync_create`].
#[no_mangle]
pub unsafe extern "C" fn labstream_sync_total_channels(sync: labstream_sync_group) -> u32 {
    let Some(g) = (sync as *const labstream_net::SyncGroup).as_ref() else {
        return 0;
    };
    g.total_channels() as u32
}

/// Pull up to `max_samples` aligned samples from `sync`.
///
/// Writes `count * total_channels` interleaved `double` values to `data_out`,
/// `count` monotonic timestamps to `ts_out`, and `count` gap bitmasks to
/// `gap_mask_out` (optional, may be null). Returns the number of samples
/// written (`>= 0`), or a negative LSL error code.
///
/// # Safety
/// `sync` must be a valid handle. `data_out` must hold `max_samples * total_channels`
/// doubles, `ts_out` must hold `max_samples` doubles, and non-null `gap_mask_out`
/// must hold `max_samples` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn labstream_sync_pull(
    sync: labstream_sync_group,
    data_out: *mut c_double,
    ts_out: *mut c_double,
    gap_mask_out: *mut u64,
    max_samples: u32,
    timeout: c_double,
) -> i32 {
    let Some(g) = (sync as *mut labstream_net::SyncGroup).as_mut() else {
        return LSL_ARGUMENT_ERROR;
    };
    if data_out.is_null() || ts_out.is_null() || max_samples == 0 {
        return LSL_ARGUMENT_ERROR;
    }
    let mut aligned = Vec::with_capacity(max_samples as usize);
    let dur = safe_timeout(timeout);
    let n = match g.pull(&mut aligned, max_samples as usize, dur) {
        Ok(n) => n,
        Err(_) => return LSL_LOST_ERROR,
    };
    let ch = g.total_channels();
    for (i, sample) in aligned.iter().take(n).enumerate() {
        *ts_out.add(i) = sample.timestamp;
        if !gap_mask_out.is_null() {
            *gap_mask_out.add(i) = sample.gap_mask;
        }
        std::ptr::copy_nonoverlapping(sample.values.as_ptr(), data_out.add(i * ch), ch);
    }
    n as i32
}

/// Destroy a [`labstream_sync_group`] returned by [`labstream_sync_create`].
///
/// # Safety
/// `sync` must be null or a valid handle that has not yet been destroyed.
#[no_mangle]
pub unsafe extern "C" fn labstream_sync_destroy(sync: labstream_sync_group) {
    if !sync.is_null() {
        drop(Box::from_raw(sync as *mut labstream_net::SyncGroup));
    }
}

/// Run network and discovery diagnostics and return the report as JSON.
///
/// Pass null or an empty string for `peers` to skip remote peer checks, or a
/// comma-separated list of IP addresses or hostnames. Pass a positive
/// `timeout` in seconds, or zero to use the default (1.5 s).
///
/// The caller frees the returned string with `lsl_destroy_string`.
///
/// # Safety
/// `peers` must be null or a valid zero-terminated string.
#[no_mangle]
pub unsafe extern "C" fn labstream_doctor_json(
    peers: *const c_char,
    timeout: c_double,
) -> *mut c_char {
    let mut opts = labstream_net::doctor::Options::default();
    if timeout.is_finite() && timeout > 0.0 {
        opts.timeout = safe_timeout(timeout);
    }
    let raw_peers = cstr(peers);
    for peer in raw_peers.split(',') {
        let trimmed = peer.trim();
        if !trimmed.is_empty() {
            opts.peers.push(trimmed.to_string());
        }
    }
    let report = labstream_net::doctor::diagnose(&opts);
    out_string(&report.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_json_returns_report_and_frees_cleanly() {
        unsafe {
            let ptr = labstream_doctor_json(std::ptr::null(), 0.2);
            assert!(!ptr.is_null());
            let json = cstr(ptr);
            lsl_destroy_string(ptr);
            assert!(json.starts_with('{') && json.ends_with('}'));
            assert!(json.contains("\"checks\":"));
            assert!(json.contains("\"fallback_discovery\":"));
        }
    }

    #[test]
    fn a_count_is_unknown_for_no_inlet_and_for_a_closed_one() {
        unsafe {
            assert_eq!(labstream_samples_lost(std::ptr::null_mut()), -1);
            assert_eq!(labstream_samples_resent(std::ptr::null_mut()), -1);
            let info = lsl_create_streaminfo(
                b"CapiCount0\0".as_ptr() as *const c_char,
                b"Test\0".as_ptr() as *const c_char,
                1,
                100.0,
                1,
                b"capi0\0".as_ptr() as *const c_char,
            );
            // The inlet has not opened its stream yet.
            let inlet = lsl_create_inlet(info, 360, 0, 1);
            assert_eq!(labstream_samples_lost(inlet), -1);
            assert_eq!(labstream_samples_resent(inlet), -1);
            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn two_labstream_peers_give_both_counts() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiCount1\0".as_ptr() as *const c_char,
                b"Test\0".as_ptr() as *const c_char,
                1,
                100.0,
                1,
                b"capi1\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 1);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(labstream_inlet_on_shm(inlet), 1);
            // SHM transfers raw bytes directly, so wire compression stays off.
            assert_eq!(labstream_inlet_compressed(inlet), 0);
            assert!(labstream_inlet_compression_ratio(inlet).is_nan());
            assert_eq!(labstream_samples_lost(inlet), 0);
            assert_eq!(labstream_samples_resent(inlet), 0);

            let mut health = std::mem::zeroed::<labstream_inlet_health>();
            assert_eq!(
                labstream_inlet_health(std::ptr::null_mut(), &mut health),
                LSL_ARGUMENT_ERROR
            );
            assert_eq!(labstream_inlet_health(inlet, &mut health), LSL_NO_ERROR);
            assert_eq!(health.connected, 1);
            assert_eq!(health.lost, 0);
            assert_eq!(health.resent, 0);
            assert_eq!(health.dropped, 0);
            assert_eq!(health.recoveries, 0);
            assert_eq!(health.gap_count, 0);

            // Outlet consumer health reports the connected inlet.
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);
            let n_consumers = labstream_outlet_consumers(outlet, std::ptr::null_mut(), 0);
            assert_eq!(n_consumers, 1);
            let mut consumers = [std::mem::zeroed::<labstream_consumer_health>(); 4];
            assert_eq!(
                labstream_outlet_consumers(outlet, consumers.as_mut_ptr(), 4),
                1
            );
            assert!(consumers[0].id >= 1);
            assert!(consumers[0].capacity > 0);
            assert_eq!(consumers[0].dropped, 0);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_inlet_gaps_reports_dropped_interval() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiGap0\0".as_ptr() as *const c_char,
                b"Test\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                1,
                b"capigap0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            // For an irregular stream, `max_buflen = 1` sets a 100-sample buffer.
            let inlet = lsl_create_inlet(full, 1, 0, 1);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            // Pull sample 0 at ts = 100.0 so the reader has a baseline.
            let v0 = 0.0f32;
            lsl_push_sample_ft(outlet, &v0, 100.0);
            let mut got = 0.0f32;
            let t0 = lsl_pull_sample_f(inlet, &mut got, 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(t0, 100.0);

            // Push 150 samples in small paced groups so the outlet queue drains
            // cleanly and the 100-sample inlet queue overflows by 50.
            for k in 1..=150 {
                let v = k as f32;
                lsl_push_sample_ft(outlet, &v, 100.0 + k as f64);
                if k % 25 == 0 {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut health = std::mem::zeroed::<labstream_inlet_health>();
            while std::time::Instant::now() < deadline {
                labstream_inlet_health(inlet, &mut health);
                if health.dropped >= 50 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(health.dropped >= 50, "expected drops, got {health:?}");

            // Pull the surviving sample to finalize the drop gap.
            let t_next = lsl_pull_sample_f(inlet, &mut got, 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(t_next > 100.0);

            let count = labstream_inlet_gaps(inlet, std::ptr::null_mut(), 0);
            assert!(count >= 1, "expected at least one gap, got {count}");
            let mut gaps = [std::mem::zeroed::<labstream_gap>(); 8];
            let taken = labstream_inlet_take_gaps(inlet, gaps.as_mut_ptr(), 8);
            assert!(taken >= 1);
            assert_eq!(gaps[0].kind, LABSTREAM_GAP_DROPPED);
            assert_eq!(gaps[0].start, 100.0);
            assert_eq!(gaps[0].end, t_next);
            assert_eq!(gaps[0].count, health.dropped);
            assert_eq!(labstream_inlet_gaps(inlet, std::ptr::null_mut(), 0), 0);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_create_inlet_selected_filters_channels_and_updates_fullinfo() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiSel0\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                6,
                4000.0,
                1,
                b"capisel0\0".as_ptr() as *const c_char,
            );
            let desc = lsl_get_desc(info);
            let chs_node = lsl_append_child(desc, b"channels\0".as_ptr() as *const c_char);
            for idx in 0..6 {
                let ch = lsl_append_child(chs_node, b"channel\0".as_ptr() as *const c_char);
                let label = format!("E{idx}\0");
                lsl_append_child_value(
                    ch,
                    b"label\0".as_ptr() as *const c_char,
                    label.as_ptr() as *const c_char,
                );
            }
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let pub_info = lsl_get_info(outlet);
            let wanted = [4u32, 1];
            let inlet = labstream_create_inlet_selected(
                pub_info,
                360,
                0,
                0,
                wanted.as_ptr(),
                wanted.len() as u32,
                1,
            );
            assert!(!inlet.is_null());
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let full = lsl_get_fullinfo(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_get_channel_count(full), 2);
            let xml_ptr = lsl_get_xml(full);
            let xml = cstr(xml_ptr);
            lsl_destroy_string(xml_ptr);
            assert!(xml.contains("<label>E4</label>"), "xml={xml}");
            assert!(xml.contains("<label>E1</label>"), "xml={xml}");
            assert!(!xml.contains("<label>E0</label>"), "xml={xml}");
            lsl_destroy_streaminfo(full);

            let sample = [10.0f32, 20.0, 30.0, 40.0, 50.0, 60.0];
            lsl_push_sample_ft(outlet, sample.as_ptr(), 123.5);
            let mut got = [0.0f32; 2];
            let ts = lsl_pull_sample_f(inlet, got.as_mut_ptr(), 2, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts, 123.5);
            assert_eq!(got, [50.0, 20.0]);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(pub_info);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_device_delay_and_drift_clock_are_opt_in_and_accurate() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiCalib0\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                500.0,
                1,
                b"capicalib0\0".as_ptr() as *const c_char,
            );
            assert!(labstream_streaminfo_device_delay(info).is_nan());
            assert_eq!(
                labstream_streaminfo_set_device_delay(info, 0.025, 0.0003),
                LSL_NO_ERROR
            );
            assert!((labstream_streaminfo_device_delay(info) - 0.025).abs() < 1e-6);

            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let pub_info = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(pub_info, 360, 0, 0);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            // Default: timestamps are unchanged (opt-in criterion).
            let v = 1.0f32;
            lsl_push_sample_ft(outlet, &v, 100.025);
            let mut got = 0.0f32;
            let ts_raw = lsl_pull_sample_f(inlet, &mut got, 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts_raw.to_bits(), 100.025f64.to_bits());

            // Enable opt-in DEVICE_DELAY: reads `<desc><synchronization><offset_mean>`
            // automatically and subtracts 0.025 s.
            assert_eq!(
                lsl_set_postprocessing(inlet, LABSTREAM_POST_DEVICE_DELAY),
                LSL_NO_ERROR
            );
            assert!((labstream_inlet_device_delay(inlet) - 0.025).abs() < 1e-6);
            lsl_push_sample_ft(outlet, &v, 200.025);
            let ts_adj = lsl_pull_sample_f(inlet, &mut got, 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!((ts_adj - 200.0).abs() < 1e-6);

            // Wait for time sync burst and check drift clock C API.
            let _ = lsl_time_correction(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(labstream_inlet_clock_drift(inlet).is_finite());
            assert!(labstream_inlet_smooth_time_correction(inlet, 200.0).is_finite());

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(pub_info);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_live_metadata_round_trips_in_order() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiMeta0\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                250.0,
                1,
                b"capimeta0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let pub_info = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(pub_info, 360, 0, 0);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);
            assert_eq!(labstream_inlet_has_live_metadata(inlet), 1);

            let v = 1.0f32;
            lsl_push_sample_ft(outlet, &v, 50.0);
            assert_eq!(
                labstream_outlet_push_metadata(
                    outlet,
                    b"impedance/Fp1\0".as_ptr() as *const c_char,
                    b"3.8 kOhm\0".as_ptr() as *const c_char,
                    50.5,
                ),
                LSL_NO_ERROR
            );

            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while labstream_inlet_metadata_count(inlet) < 1 && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(labstream_inlet_metadata_count(inlet) >= 1);

            let mut kbuf = [0 as c_char; 64];
            let mut vbuf = [0 as c_char; 64];
            let mut ts = 0.0;
            let mut seq = 0u64;
            assert_eq!(
                labstream_inlet_pull_metadata(
                    inlet,
                    kbuf.as_mut_ptr(),
                    kbuf.len() as u32,
                    vbuf.as_mut_ptr(),
                    vbuf.len() as u32,
                    &mut ts,
                    &mut seq,
                ),
                1
            );
            assert_eq!(
                CStr::from_ptr(kbuf.as_ptr()).to_str().unwrap(),
                "impedance/Fp1"
            );
            assert_eq!(CStr::from_ptr(vbuf.as_ptr()).to_str().unwrap(), "3.8 kOhm");
            assert_eq!(ts.to_bits(), 50.5f64.to_bits());
            assert_eq!(seq, 1);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(pub_info);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn header_declares_all_labstream_extensions() {
        let header = include_str!("../include/labstream.h");
        let functions = [
            "labstream_create_inlet_selected(",
            "labstream_samples_lost(",
            "labstream_samples_resent(",
            "labstream_inlet_health(",
            "labstream_inlet_gaps(",
            "labstream_inlet_take_gaps(",
            "labstream_outlet_consumers(",
            "labstream_outlet_history_ram_bytes(",
            "labstream_outlet_history_disk_bytes(",
            "labstream_inlet_on_shm(",
            "labstream_inlet_compressed(",
            "labstream_inlet_compression_ratio(",
            "labstream_inlet_clock_drift(",
            "labstream_inlet_smooth_time_correction(",
            "labstream_streaminfo_set_device_delay(",
            "labstream_streaminfo_device_delay(",
            "labstream_inlet_set_device_delay(",
            "labstream_inlet_device_delay(",
            "labstream_outlet_push_metadata(",
            "labstream_inlet_has_live_metadata(",
            "labstream_inlet_metadata_count(",
            "labstream_inlet_pull_metadata(",
            "labstream_streaminfo_is_relayed(",
            "labstream_ws_bridge_start(",
            "labstream_ws_bridge_port(",
            "labstream_ws_bridge_stop(",
            "labstream_set_encryption(",
            "labstream_inlet_encrypted(",
            "labstream_sync_create(",
            "labstream_sync_total_channels(",
            "labstream_sync_pull(",
            "labstream_sync_destroy(",
            "labstream_doctor_json(",
        ];
        for name in functions {
            assert!(header.contains(name), "labstream.h is missing {name}");
        }
        for item in [
            "struct labstream_inlet_health",
            "struct labstream_gap",
            "struct labstream_consumer_health",
            "#define LABSTREAM_GAP_LOST 0",
            "#define LABSTREAM_GAP_DROPPED 1",
            "#define LABSTREAM_POST_DRIFT 16u",
            "#define LABSTREAM_POST_DEVICE_DELAY 32u",
        ] {
            assert!(header.contains(item), "labstream.h is missing {item}");
        }
    }

    #[test]
    fn library_info_reports_labstream_version() {
        unsafe {
            assert_eq!(
                cstr(lsl_library_info()),
                concat!("labstream ", env!("CARGO_PKG_VERSION"), " (protocol 1.10)")
            );
        }
    }

    #[test]
    fn pull_chunk_str_nulls_unused_slots_on_reused_buffer() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiStrChunk0\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capistrchunk0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 1);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let mut data = [std::ptr::null_mut::<c_char>(); 8];
            let mut stamps = [0.0f64; 8];

            let m1 = b"M1\0".as_ptr() as *const c_char;
            let m2 = b"M2\0".as_ptr() as *const c_char;
            lsl_push_sample_str(outlet, &m1);
            lsl_push_sample_str(outlet, &m2);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while lsl_samples_available(inlet) < 2 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let n1 = lsl_pull_chunk_str(
                inlet,
                data.as_mut_ptr(),
                stamps.as_mut_ptr(),
                data.len() as c_ulong,
                stamps.len() as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n1, 2);
            assert_eq!(cstr(data[0]), "M1");
            assert_eq!(cstr(data[1]), "M2");
            for slot in &data[2..] {
                assert!(slot.is_null());
            }
            // Free every non-null slot without a clear step, as pylsl does.
            for &slot in &data {
                if !slot.is_null() {
                    lsl_destroy_string(slot);
                }
            }

            let m3 = b"M3\0".as_ptr() as *const c_char;
            lsl_push_sample_str(outlet, &m3);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while lsl_samples_available(inlet) < 1 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let n2 = lsl_pull_chunk_str(
                inlet,
                data.as_mut_ptr(),
                stamps.as_mut_ptr(),
                data.len() as c_ulong,
                stamps.len() as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n2, 1);
            assert_eq!(cstr(data[0]), "M3");
            for slot in &data[1..] {
                assert!(slot.is_null());
            }
            for &slot in &data {
                if !slot.is_null() {
                    lsl_destroy_string(slot);
                }
            }

            let n3 = lsl_pull_chunk_str(
                inlet,
                data.as_mut_ptr(),
                stamps.as_mut_ptr(),
                data.len() as c_ulong,
                stamps.len() as c_ulong,
                0.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n3, 0);
            for slot in &data {
                assert!(slot.is_null());
            }
            for &slot in &data {
                if !slot.is_null() {
                    lsl_destroy_string(slot);
                }
            }

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn pull_chunk_buf_nulls_unused_slots_on_reused_buffer() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiBufChunk0\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capibufchunk0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 1);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let mut data = [std::ptr::null_mut::<c_char>(); 8];
            let mut lengths = [0u32; 8];
            let mut stamps = [0.0f64; 8];

            let s1 = b"A\0".as_ptr() as *const c_char;
            let s2 = b"BC\0".as_ptr() as *const c_char;
            lsl_push_sample_str(outlet, &s1);
            lsl_push_sample_str(outlet, &s2);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while lsl_samples_available(inlet) < 2 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let n1 = lsl_pull_chunk_buf(
                inlet,
                data.as_mut_ptr(),
                lengths.as_mut_ptr(),
                stamps.as_mut_ptr(),
                data.len() as c_ulong,
                stamps.len() as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n1, 2);
            assert_eq!(lengths[0], 1);
            assert_eq!(lengths[1], 2);
            assert_eq!(
                std::slice::from_raw_parts(data[0] as *const u8, lengths[0] as usize),
                b"A"
            );
            assert_eq!(
                std::slice::from_raw_parts(data[1] as *const u8, lengths[1] as usize),
                b"BC"
            );
            for k in 2..data.len() {
                assert!(data[k].is_null());
                assert_eq!(lengths[k], 0);
            }
            for &slot in &data {
                if !slot.is_null() {
                    lsl_destroy_string(slot);
                }
            }

            let n2 = lsl_pull_chunk_buf(
                inlet,
                data.as_mut_ptr(),
                lengths.as_mut_ptr(),
                stamps.as_mut_ptr(),
                data.len() as c_ulong,
                stamps.len() as c_ulong,
                0.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n2, 0);
            for k in 0..data.len() {
                assert!(data[k].is_null());
                assert_eq!(lengths[k], 0);
            }
            for &slot in &data {
                if !slot.is_null() {
                    lsl_destroy_string(slot);
                }
            }

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn pull_sample_str_and_buf_null_slots_on_timeout() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiStrSample0\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capistrsample0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 1);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let mut buf = [std::ptr::null_mut::<c_char>(); 1];
            let s1 = b"S1\0".as_ptr() as *const c_char;
            lsl_push_sample_str(outlet, &s1);
            let ts1 = lsl_pull_sample_str(inlet, buf.as_mut_ptr(), 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(ts1 > 0.0);
            assert_eq!(cstr(buf[0]), "S1");
            lsl_destroy_string(buf[0]);

            let ts2 = lsl_pull_sample_str(inlet, buf.as_mut_ptr(), 1, 0.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts2, 0.0);
            assert!(buf[0].is_null());

            let mut lens = [0u32; 1];
            let s2 = b"S2\0".as_ptr() as *const c_char;
            lsl_push_sample_str(outlet, &s2);
            let ts3 =
                lsl_pull_sample_buf(inlet, buf.as_mut_ptr(), lens.as_mut_ptr(), 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(ts3 > 0.0);
            assert_eq!(lens[0], 2);
            assert_eq!(
                std::slice::from_raw_parts(buf[0] as *const u8, lens[0] as usize),
                b"S2"
            );
            lsl_destroy_string(buf[0]);

            let ts4 =
                lsl_pull_sample_buf(inlet, buf.as_mut_ptr(), lens.as_mut_ptr(), 1, 0.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts4, 0.0);
            assert!(buf[0].is_null());
            assert_eq!(lens[0], 0);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn recover_false_returns_lost_error_on_disconnect_for_string_and_numeric() {
        unsafe {
            // Part 1: string stream over TCP with recover = 0.
            let info = lsl_create_streaminfo(
                b"CapiLostStr0\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capiloststr0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let m0 = b"M0\0".as_ptr() as *const c_char;
            lsl_push_sample_str(outlet, &m0);
            let mut sbuf = [std::ptr::null_mut::<c_char>(); 4];
            let mut stamps = [0.0f64; 4];
            let n0 = lsl_pull_chunk_str(
                inlet,
                sbuf.as_mut_ptr(),
                stamps.as_mut_ptr(),
                sbuf.len() as c_ulong,
                stamps.len() as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n0, 1);
            assert_eq!(cstr(sbuf[0]), "M0");
            lsl_destroy_string(sbuf[0]);

            lsl_destroy_outlet(outlet);
            std::thread::sleep(Duration::from_millis(50));

            let t0 = std::time::Instant::now();
            let n1 = lsl_pull_chunk_str(
                inlet,
                sbuf.as_mut_ptr(),
                stamps.as_mut_ptr(),
                sbuf.len() as c_ulong,
                stamps.len() as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(n1, 0);
            assert_eq!(ec, LSL_LOST_ERROR);
            assert!(t0.elapsed() < Duration::from_millis(500));

            let t1 = std::time::Instant::now();
            let ts = lsl_pull_sample_str(inlet, sbuf.as_mut_ptr(), 1, 2.0, &mut ec);
            assert_eq!(ts, 0.0);
            assert_eq!(ec, LSL_LOST_ERROR);
            assert!(t1.elapsed() < Duration::from_millis(500));

            let t2 = std::time::Instant::now();
            let tc = lsl_time_correction(inlet, 2.0, &mut ec);
            assert_eq!(tc, 0.0);
            assert_eq!(ec, LSL_LOST_ERROR);
            assert!(t2.elapsed() < Duration::from_millis(500));

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_streaminfo(info);

            // Part 2: numeric stream over SHM with recover = 0.
            let info = lsl_create_streaminfo(
                b"CapiLostNum0\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                b"capilostnum0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            assert!(!outlet.is_null());
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let v0 = 1.25f32;
            lsl_push_sample_f(outlet, &v0);
            let mut fbuf = [0.0f32; 4];
            let n0 = lsl_pull_chunk_f(
                inlet,
                fbuf.as_mut_ptr(),
                stamps.as_mut_ptr(),
                fbuf.len() as c_ulong,
                stamps.len() as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n0, 1);
            assert_eq!(fbuf[0], 1.25);

            lsl_destroy_outlet(outlet);
            std::thread::sleep(Duration::from_millis(50));

            let t0 = std::time::Instant::now();
            let n1 = lsl_pull_chunk_f(
                inlet,
                fbuf.as_mut_ptr(),
                stamps.as_mut_ptr(),
                fbuf.len() as c_ulong,
                stamps.len() as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(n1, 0);
            assert_eq!(ec, LSL_LOST_ERROR);
            assert!(t0.elapsed() < Duration::from_millis(500));

            let t1 = std::time::Instant::now();
            let ts = lsl_pull_sample_f(inlet, fbuf.as_mut_ptr(), 1, 2.0, &mut ec);
            assert_eq!(ts, 0.0);
            assert_eq!(ec, LSL_LOST_ERROR);
            assert!(t1.elapsed() < Duration::from_millis(500));

            let t2 = std::time::Instant::now();
            let tsv = lsl_pull_sample_v(
                inlet,
                fbuf.as_mut_ptr() as *mut c_void,
                std::mem::size_of::<f32>() as c_int,
                2.0,
                &mut ec,
            );
            assert_eq!(tsv, 0.0);
            assert_eq!(ec, LSL_LOST_ERROR);
            assert!(t2.elapsed() < Duration::from_millis(500));

            let t3 = std::time::Instant::now();
            let tc = lsl_time_correction(inlet, 2.0, &mut ec);
            assert_eq!(tc, 0.0);
            assert_eq!(ec, LSL_LOST_ERROR);
            assert!(t3.elapsed() < Duration::from_millis(500));

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn pull_chunk_str_drains_buffered_samples_before_reporting_lost_error() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiLostDrain0\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capilostdrain0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let b1 = b"B1\0".as_ptr() as *const c_char;
            let b2 = b"B2\0".as_ptr() as *const c_char;
            lsl_push_sample_str(outlet, &b1);
            lsl_push_sample_str(outlet, &b2);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while lsl_samples_available(inlet) < 2 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(lsl_samples_available(inlet), 2);

            lsl_destroy_outlet(outlet);
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let mut health = std::mem::zeroed::<labstream_inlet_health>();
            while std::time::Instant::now() < deadline {
                labstream_inlet_health(inlet, &mut health);
                if health.connected == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(health.connected, 0);

            let mut data = [std::ptr::null_mut::<c_char>(); 4];
            let mut stamps = [0.0f64; 4];
            let n1 = lsl_pull_chunk_str(
                inlet,
                data.as_mut_ptr(),
                stamps.as_mut_ptr(),
                data.len() as c_ulong,
                stamps.len() as c_ulong,
                1.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n1, 2);
            assert_eq!(cstr(data[0]), "B1");
            assert_eq!(cstr(data[1]), "B2");
            for &slot in &data {
                if !slot.is_null() {
                    lsl_destroy_string(slot);
                }
            }

            let n2 = lsl_pull_chunk_str(
                inlet,
                data.as_mut_ptr(),
                stamps.as_mut_ptr(),
                data.len() as c_ulong,
                stamps.len() as c_ulong,
                1.0,
                &mut ec,
            );
            assert_eq!(n2, 0);
            assert_eq!(ec, LSL_LOST_ERROR);
            for slot in &data {
                assert!(slot.is_null());
            }

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_cross_format_push_and_pull_convert_on_shm_and_tcp() {
        unsafe {
            // Test A: Float32 2-channel local SHM stream with mismatched push & pull.
            let info = lsl_create_streaminfo(
                b"CapiConvNum0\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                2,
                100.0,
                Format::Float32 as c_int,
                b"capiconvnum0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            if outlet.is_null() {
                eprintln!("no local network; skipping");
                lsl_destroy_streaminfo(info);
                return;
            }
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            let mut ec = 0;
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(labstream_inlet_on_shm(inlet), 1);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let d_in = [1.5f64, -2.25f64];
            assert_eq!(
                lsl_push_sample_dtp(outlet, d_in.as_ptr(), 10.0, 1),
                LSL_NO_ERROR
            );
            let i_in = [10i32, 20i32];
            assert_eq!(
                lsl_push_chunk_itp(outlet, i_in.as_ptr(), 2 as c_ulong, 20.0, 1),
                LSL_NO_ERROR
            );
            let s_in = [
                b"3.5\0".as_ptr() as *const c_char,
                b"-4.5\0".as_ptr() as *const c_char,
            ];
            assert_eq!(
                lsl_push_sample_strtp(outlet, s_in.as_ptr(), 30.0, 1),
                LSL_NO_ERROR
            );

            // Sample 1: pull Float32 SHM sample as Double64.
            let mut d_out = [0.0f64; 2];
            let ts1 = lsl_pull_sample_d(inlet, d_out.as_mut_ptr(), 2, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts1, 10.0);
            assert_eq!(d_out, [1.5, -2.25]);

            // Sample 2: pull Float32 SHM sample as Int32 chunk (1 sample = 2 values).
            let mut i_out = [0i32; 2];
            let mut stamps = [0.0f64; 1];
            let n2 = lsl_pull_chunk_i(
                inlet,
                i_out.as_mut_ptr(),
                stamps.as_mut_ptr(),
                2 as c_ulong,
                1 as c_ulong,
                2.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(n2, 2);
            assert_eq!(stamps[0], 20.0);
            assert_eq!(i_out, [10, 20]);

            // Sample 3: pull Float32 SHM sample as strings (must not be NULL or Debug text).
            let mut s_out = [std::ptr::null_mut::<c_char>(); 2];
            let ts3 = lsl_pull_sample_str(inlet, s_out.as_mut_ptr(), 2, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts3, 30.0);
            assert!(!s_out[0].is_null() && !s_out[1].is_null());
            assert_eq!(cstr(s_out[0]), "3.5");
            assert_eq!(cstr(s_out[1]), "-4.5");
            lsl_destroy_string(s_out[0]);
            lsl_destroy_string(s_out[1]);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);

            // Test B: String 1-channel TCP stream with numeric pushes and numeric pull.
            let info = lsl_create_streaminfo(
                b"CapiConvStr0\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capiconvstr0\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            assert!(!outlet.is_null());
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            lsl_open_stream(inlet, 5.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 5.0), 1);

            let v_i = 42i32;
            assert_eq!(lsl_push_sample_itp(outlet, &v_i, 40.0, 1), LSL_NO_ERROR);
            let v_f = 1.5f32;
            assert_eq!(lsl_push_sample_ftp(outlet, &v_f, 50.0, 1), LSL_NO_ERROR);

            let mut s1 = [std::ptr::null_mut::<c_char>(); 1];
            let ts_s1 = lsl_pull_sample_str(inlet, s1.as_mut_ptr(), 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts_s1, 40.0);
            assert_eq!(cstr(s1[0]), "42");
            lsl_destroy_string(s1[0]);

            let mut d2 = 0.0f64;
            let ts_d2 = lsl_pull_sample_d(inlet, &mut d2, 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(ts_d2, 50.0);
            assert_eq!(d2, 1.5);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);

            // Test C: Undefined format returns LSL_ARGUMENT_ERROR on push.
            let info = lsl_create_streaminfo(
                b"CapiConvUndef\0".as_ptr() as *const c_char,
                b"Test\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::Undefined as c_int,
                b"capiconvundef\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            assert!(!outlet.is_null());
            let f = 1.0f32;
            assert_eq!(lsl_push_sample_f(outlet, &f), LSL_ARGUMENT_ERROR);
            let sp = b"hi\0".as_ptr() as *const c_char;
            assert_eq!(lsl_push_sample_str(outlet, &sp), LSL_ARGUMENT_ERROR);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_chunk_abi_uses_c_ulong() {
        let _: unsafe extern "C" fn(
            lsl_inlet,
            *mut f32,
            *mut c_double,
            c_ulong,
            c_ulong,
            c_double,
            *mut i32,
        ) -> c_ulong = lsl_pull_chunk_f;
        let _: unsafe extern "C" fn(lsl_outlet, *const f32, c_ulong, c_double, c_int) -> i32 =
            lsl_push_chunk_ftp;
        let _: unsafe extern "C" fn(
            lsl_inlet,
            *mut *mut c_char,
            *mut u32,
            *mut c_double,
            c_ulong,
            c_ulong,
            c_double,
            *mut i32,
        ) -> c_ulong = lsl_pull_chunk_buf;
        let _: unsafe extern "C" fn(
            lsl_outlet,
            *const *const c_char,
            *const u32,
            c_ulong,
            c_double,
            c_int,
        ) -> i32 = lsl_push_chunk_buftp;
    }

    #[test]
    fn capi_time_correction_works_before_open_and_after_close() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiTimeCorr\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                b"capitimecorr\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            assert!(!outlet.is_null());
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 1);
            assert!(!inlet.is_null());

            // Before open_stream: time_correction and time_correction_ex succeed.
            let mut ec = -99;
            let mut remote = -1.0;
            let mut unc = -1.0;
            let off = lsl_time_correction_ex(inlet, &mut remote, &mut unc, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(off.abs() < 0.5);
            assert!(remote > 0.0);
            assert!((0.0..0.5).contains(&unc));

            // Open and then close, then call time_correction again.
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            lsl_close_stream(inlet);

            let off2 = lsl_time_correction(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(off2.abs() < 0.5);

            // Zero timeout on unopened inlet reports timeout and zeroes out-params.
            remote = 123.0;
            unc = 456.0;
            let off3 = lsl_time_correction_ex(inlet, &mut remote, &mut unc, 0.0, &mut ec);
            assert_eq!(ec, LSL_TIMEOUT_ERROR);
            assert_eq!(off3, 0.0);
            assert_eq!(remote, 0.0);
            assert_eq!(unc, 0.0);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_pull_chunk_with_null_timestamps_returns_samples() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiNullStamps\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                2,
                100.0,
                Format::Float32 as c_int,
                b"capinullstamps\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 2.0), 1);

            let s1 = [1.0f32, 2.0];
            let s2 = [3.0f32, 4.0];
            assert_eq!(lsl_push_sample_f(outlet, s1.as_ptr()), LSL_NO_ERROR);
            assert_eq!(lsl_push_sample_f(outlet, s2.as_ptr()), LSL_NO_ERROR);

            let mut buf = [0.0f32; 4];
            let mut total = 0usize;
            for _ in 0..20 {
                if total == 4 {
                    break;
                }
                let got = lsl_pull_chunk_f(
                    inlet,
                    buf[total..].as_mut_ptr(),
                    std::ptr::null_mut(),
                    (4 - total) as c_ulong,
                    0,
                    0.5,
                    &mut ec,
                ) as usize;
                assert_eq!(ec, LSL_NO_ERROR);
                total += got;
            }
            assert_eq!(total, 4);
            assert_eq!(buf, [1.0, 2.0, 3.0, 4.0]);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);

            // Also verify typed string chunk pull with null timestamps.
            let sinfo = lsl_create_streaminfo(
                b"CapiNullStampsStr\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capinullstampsstr\0".as_ptr() as *const c_char,
            );
            let soutlet = lsl_create_outlet(sinfo, 0, 360);
            let sfull = lsl_get_info(soutlet);
            let sinlet = lsl_create_inlet(sfull, 360, 0, 0);
            lsl_open_stream(sinlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(soutlet, 2.0), 1);

            let m = b"evt\0".as_ptr() as *const c_char;
            assert_eq!(lsl_push_sample_str(soutlet, &m), LSL_NO_ERROR);

            let mut out = [std::ptr::null_mut::<c_char>(); 4];
            let got = lsl_pull_chunk_str(
                sinlet,
                out.as_mut_ptr(),
                std::ptr::null_mut(),
                4,
                0,
                1.0,
                &mut ec,
            ) as usize;
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(got, 1);
            assert_eq!(cstr(out[0]), "evt");
            lsl_destroy_string(out[0]);

            lsl_destroy_inlet(sinlet);
            lsl_destroy_streaminfo(sfull);
            lsl_destroy_outlet(soutlet);
            lsl_destroy_streaminfo(sinfo);
        }
    }

    #[test]
    fn capi_get_fullinfo_returns_null_on_error_and_open_distinguishes_lost_vs_timeout() {
        unsafe {
            // Bind and drop an ephemeral loopback port outside LSL's shared
            // 16572..16604 port range so parallel tests cannot reuse it.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("ephemeral port");
            let dead_port = listener.local_addr().unwrap().port();
            drop(listener);
            let xml = CString::new(format!(
                "<?xml version=\"1.0\"?><info>\
                 <name>CapiLostFullinfo</name><type>EEG</type>\
                 <channel_count>1</channel_count><channel_format>float32</channel_format>\
                 <source_id>capilostfullinfo</source_id><nominal_srate>100</nominal_srate>\
                 <version>1.100000000000000</version><created_at>0</created_at>\
                 <uid>uid-capilostfullinfo</uid><session_id>default</session_id>\
                 <hostname>localhost</hostname><v4address>127.0.0.1</v4address>\
                 <v4data_port>{dead_port}</v4data_port><v4service_port>{dead_port}</v4service_port>\
                 <v6address></v6address><v6data_port>0</v6data_port><v6service_port>0</v6service_port>\
                 <desc /></info>"
            ))
            .unwrap();
            let full = lsl_streaminfo_from_xml(xml.as_ptr());

            let inlet_no_rec = lsl_create_inlet(full, 360, 0, 0);
            let mut ec = -99;

            // Zero timeout returns timeout without connecting.
            lsl_open_stream(inlet_no_rec, 0.0, &mut ec);
            assert_eq!(ec, LSL_TIMEOUT_ERROR);

            // Non-finite and huge timeouts do not panic.
            lsl_open_stream(inlet_no_rec, f64::NAN, &mut ec);
            assert_eq!(ec, LSL_TIMEOUT_ERROR);
            assert_eq!(
                lsl_get_fullinfo(inlet_no_rec, f64::NAN, &mut ec),
                std::ptr::null_mut()
            );
            assert_eq!(ec, LSL_TIMEOUT_ERROR);

            // Non-recovering open against dead outlet returns LSL_LOST_ERROR.
            // Windows loopback SYN retries take ~2 s before reporting WSAECONNREFUSED.
            lsl_open_stream(inlet_no_rec, 5.0, &mut ec);
            assert_eq!(ec, LSL_LOST_ERROR);

            // lsl_get_fullinfo against dead outlet returns null + LSL_LOST_ERROR.
            let got = lsl_get_fullinfo(inlet_no_rec, 5.0, &mut ec);
            assert!(got.is_null());
            assert_eq!(ec, LSL_LOST_ERROR);

            // Recovering open against dead outlet returns LSL_TIMEOUT_ERROR.
            let inlet_rec = lsl_create_inlet(full, 360, 0, 1);
            lsl_open_stream(inlet_rec, 0.2, &mut ec);
            assert_eq!(ec, LSL_TIMEOUT_ERROR);
            let got_rec = lsl_get_fullinfo(inlet_rec, 0.2, &mut ec);
            assert!(got_rec.is_null());
            assert_eq!(ec, LSL_TIMEOUT_ERROR);

            // Huge timeout does not panic on wait_for_consumers or pull.
            let mut sample = 0.0f32;
            let _ = lsl_pull_sample_f(inlet_no_rec, &mut sample, 1, f64::INFINITY, &mut ec);
            assert_eq!(ec, LSL_LOST_ERROR);
            let _ = lsl_pull_sample_f(inlet_no_rec, &mut sample, 1, 1e300, &mut ec);
            assert_eq!(ec, LSL_LOST_ERROR);

            lsl_destroy_inlet(inlet_rec);
            lsl_destroy_inlet(inlet_no_rec);
            lsl_destroy_streaminfo(full);
        }
    }

    #[test]
    fn capi_resolve_all_waits_and_bypred_filters_session() {
        unsafe {
            let info1 = lsl_create_streaminfo(
                b"CapiResAllA\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                b"capiresalla\0".as_ptr() as *const c_char,
            );
            let info2 = lsl_create_streaminfo(
                b"CapiResAllB\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                b"capiresallb\0".as_ptr() as *const c_char,
            );
            let out1 = lsl_create_outlet(info1, 0, 360);
            let out2 = lsl_create_outlet(info2, 0, 360);

            let mut results = [std::ptr::null_mut::<c_void>(); 64];
            let n = lsl_resolve_all(results.as_mut_ptr(), 64, 0.4);
            let mut names = Vec::new();
            for &h in results.iter().take(n.max(0) as usize) {
                names.push(cstr(lsl_get_name(h)));
                lsl_destroy_streaminfo(h);
            }
            assert!(
                names.iter().any(|x| x == "CapiResAllA"),
                "missing CapiResAllA in {names:?}"
            );
            assert!(
                names.iter().any(|x| x == "CapiResAllB"),
                "missing CapiResAllB in {names:?}"
            );

            // lsl_resolve_bypred enforces the current session_id.
            let mut pred_res = [std::ptr::null_mut::<c_void>(); 4];
            let pn = lsl_resolve_bypred(
                pred_res.as_mut_ptr(),
                4,
                b"name='CapiResAllA'\0".as_ptr() as *const c_char,
                1,
                1.0,
            );
            assert!(pn >= 1);
            for &h in pred_res.iter().take(pn.max(0) as usize) {
                lsl_destroy_streaminfo(h);
            }

            lsl_destroy_outlet(out2);
            lsl_destroy_outlet(out1);
            lsl_destroy_streaminfo(info2);
            lsl_destroy_streaminfo(info1);
        }
    }

    #[test]
    fn capi_push_str_preserves_non_utf8_bytes() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiRawBytes\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capirawbytes\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 2.0), 1);

            let raw: [u8; 4] = [0xff, 0xfe, 0x41, 0x00];
            let ptr = raw.as_ptr() as *const c_char;
            assert_eq!(lsl_push_sample_str(outlet, &ptr), LSL_NO_ERROR);

            let mut out = [std::ptr::null_mut::<c_char>(); 1];
            let ts = lsl_pull_sample_str(inlet, out.as_mut_ptr(), 1, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(ts > 0.0);
            assert!(!out[0].is_null());
            let got = CStr::from_ptr(out[0]).to_bytes();
            assert_eq!(got, &[0xff, 0xfe, 0x41]);
            lsl_destroy_string(out[0]);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_inlet_set_device_delay_persists_before_open() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiDevDelayPreOpen\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                b"capidevdelaypreopen\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            assert_eq!(labstream_inlet_set_device_delay(inlet, 0.042), LSL_NO_ERROR);
            assert!((labstream_inlet_device_delay(inlet) - 0.042).abs() < 1e-9);

            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!((labstream_inlet_device_delay(inlet) - 0.042).abs() < 1e-9);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_selected_inlet_pull_chunk_and_pull_v_use_selected_channel_count() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiSelPull\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                4,
                100.0,
                Format::Float32 as c_int,
                b"capiselpull\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            let full = lsl_get_info(outlet);
            let sel = [1u32, 3u32];
            let inlet = labstream_create_inlet_selected(full, 360, 0, 0, sel.as_ptr(), 2, 1);
            assert!(!inlet.is_null());
            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 2.0), 1);

            let s1 = [10.0f32, 20.0, 30.0, 40.0];
            let s2 = [50.0f32, 60.0, 70.0, 80.0];
            assert_eq!(lsl_push_sample_f(outlet, s1.as_ptr()), LSL_NO_ERROR);
            assert_eq!(lsl_push_sample_f(outlet, s2.as_ptr()), LSL_NO_ERROR);

            // lsl_pull_sample_v accepts 2 * 4 = 8 bytes (not 4 * 4 = 16).
            let mut vbuf = [0.0f32; 2];
            let ts = lsl_pull_sample_v(inlet, vbuf.as_mut_ptr() as *mut c_void, 8, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert!(ts > 0.0);
            assert_eq!(vbuf, [20.0, 40.0]);

            // lsl_pull_chunk_f accepts 2-element buffer for 1 selected sample.
            let mut cbuf = [0.0f32; 2];
            let mut cstamp = [0.0f64; 1];
            let got = lsl_pull_chunk_f(
                inlet,
                cbuf.as_mut_ptr(),
                cstamp.as_mut_ptr(),
                2,
                1,
                2.0,
                &mut ec,
            );
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(got, 2);
            assert_eq!(cbuf, [60.0, 80.0]);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_was_clock_reset_and_smoothing_halftime_work() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiClockResetHt\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                b"capiclockresetht\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 1);
            assert_eq!(lsl_smoothing_halftime(inlet, 12.5), LSL_NO_ERROR);
            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_was_clock_reset(inlet), 0);
            let bx = &*(inlet as *const InletBox);
            assert!((bx.inlet.as_ref().unwrap().smoothing_halftime() - 12.5).abs() < 1e-6);

            assert_eq!(lsl_smoothing_halftime(inlet, 45.0), LSL_NO_ERROR);
            assert!((bx.inlet.as_ref().unwrap().smoothing_halftime() - 45.0).abs() < 1e-6);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_stream_info_matches_query_sees_desc_edits() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiDescMatch\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                b"capidescmatch\0".as_ptr() as *const c_char,
            );
            let desc = lsl_get_desc(info);
            lsl_append_child_value(
                desc,
                b"manufacturer\0".as_ptr() as *const c_char,
                b"Phasic\0".as_ptr() as *const c_char,
            );
            assert_eq!(
                lsl_stream_info_matches_query(
                    info,
                    b"desc/manufacturer='Phasic'\0".as_ptr() as *const c_char,
                ),
                1
            );
            assert_eq!(
                lsl_stream_info_matches_query(
                    info,
                    b"desc/manufacturer='Other'\0".as_ptr() as *const c_char,
                ),
                0
            );
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_pull_sample_rejects_buffer_smaller_than_channel_count() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiShortBuf\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                3,
                100.0,
                Format::Float32 as c_int,
                b"capishortbuf\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet(full, 360, 0, 0);
            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);

            let mut fbuf = [0.0f32; 2];
            assert_eq!(
                lsl_pull_sample_f(inlet, fbuf.as_mut_ptr(), 2, 0.1, &mut ec),
                0.0
            );
            assert_eq!(ec, LSL_ARGUMENT_ERROR);
            assert_eq!(
                lsl_pull_sample_f(inlet, fbuf.as_mut_ptr(), -1, 0.1, &mut ec),
                0.0
            );
            assert_eq!(ec, LSL_ARGUMENT_ERROR);

            let mut sbuf = [std::ptr::null_mut::<c_char>(); 2];
            assert_eq!(
                lsl_pull_sample_str(inlet, sbuf.as_mut_ptr(), 2, 0.1, &mut ec),
                0.0
            );
            assert_eq!(ec, LSL_ARGUMENT_ERROR);

            let mut blens = [0u32; 2];
            assert_eq!(
                lsl_pull_sample_buf(
                    inlet,
                    sbuf.as_mut_ptr(),
                    blens.as_mut_ptr(),
                    2,
                    0.1,
                    &mut ec
                ),
                0.0
            );
            assert_eq!(ec, LSL_ARGUMENT_ERROR);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_take_gaps_paginates_without_dropping_overflow_gaps() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiTakeGapsPage\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capitakegapspage\0".as_ptr() as *const c_char,
            );
            let outlet = lsl_create_outlet(info, 0, 360);
            let full = lsl_get_info(outlet);
            // Buffer of 2 samples (flags = 1 = transp_bufsize_samples).
            let inlet = lsl_create_inlet_ex(full, 2, 0, 0, 1);
            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 2.0), 1);

            let m = b"x\0".as_ptr() as *const c_char;
            // Create two distinct finalized drop gaps.
            for burst in 0..2 {
                let before = labstream_inlet_gaps(inlet, std::ptr::null_mut(), 0);
                for k in 0..6 {
                    let ts = 100.0 + burst as f64 * 10.0 + k as f64;
                    assert_eq!(lsl_push_sample_strt(outlet, &m, ts), LSL_NO_ERROR);
                }
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while labstream_inlet_gaps(inlet, std::ptr::null_mut(), 0) <= before
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    labstream_inlet_gaps(inlet, std::ptr::null_mut(), 0) > before,
                    "expected burst {burst} to record an overflow gap"
                );
                let target_ts = 100.0 + burst as f64 * 10.0 + 5.0;
                let mut seen_last = false;
                for _ in 0..16 {
                    let mut out = [std::ptr::null_mut::<c_char>(); 1];
                    let ts = lsl_pull_sample_str(inlet, out.as_mut_ptr(), 1, 1.0, &mut ec);
                    if !out[0].is_null() {
                        lsl_destroy_string(out[0]);
                    }
                    if ts >= target_ts {
                        seen_last = true;
                        break;
                    }
                }
                assert!(seen_last, "expected to drain last sample of burst {burst}");
            }

            let total = labstream_inlet_gaps(inlet, std::ptr::null_mut(), 0);
            assert!(
                total >= 2,
                "expected at least 2 finalized gaps, got {total}"
            );

            let mut drained = Vec::new();
            let mut single = labstream_gap {
                start: 0.0,
                end: 0.0,
                count: 0,
                kind: 0,
            };
            loop {
                let n = labstream_inlet_take_gaps(inlet, &mut single, 1);
                if n == 0 {
                    break;
                }
                assert_eq!(n, 1);
                drained.push(single);
            }
            assert_eq!(drained.len(), total as usize);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_create_outlet_ex_caps_buffer_and_rejects_conflicting_flags() {
        unsafe {
            let info = lsl_create_streaminfo(
                b"CapiOutletCap\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capioutletcap\0".as_ptr() as *const c_char,
            );
            // Conflicting transp_bufsize_samples (1) | transp_bufsize_thousandths (2) -> null.
            assert!(lsl_create_outlet_ex(info, 0, 10, 1 | 2).is_null());
            assert!(lsl_create_inlet_ex(info, 10, 0, 0, 1 | 2).is_null());

            // Cap outlet send buffer to 4 samples via transp_bufsize_samples (1).
            let outlet = lsl_create_outlet_ex(info, 0, 4, 1);
            assert!(!outlet.is_null());
            let full = lsl_get_info(outlet);
            let inlet = lsl_create_inlet_ex(full, 1000, 0, 0, 1);
            let mut ec = -99;
            lsl_open_stream(inlet, 2.0, &mut ec);
            assert_eq!(ec, LSL_NO_ERROR);
            assert_eq!(lsl_wait_for_consumers(outlet, 2.0), 1);

            let mut ch = labstream_consumer_health {
                id: 0,
                fill: 0,
                capacity: 0,
                dropped: 0,
            };
            let n = labstream_outlet_consumers(outlet, &mut ch, 1);
            assert_eq!(n, 1);
            assert_eq!(ch.capacity, 4);

            lsl_destroy_inlet(inlet);
            lsl_destroy_streaminfo(full);
            lsl_destroy_outlet(outlet);
            lsl_destroy_streaminfo(info);
        }
    }

    #[test]
    fn capi_empty_chunk_pushes_accept_null_pointers() {
        unsafe {
            let info_f = lsl_create_streaminfo(
                b"CapiEmptyF\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                2,
                100.0,
                Format::Float32 as c_int,
                b"capiemptyf\0".as_ptr() as *const c_char,
            );
            let out_f = lsl_create_outlet(info_f, 0, 10);
            assert_eq!(lsl_push_chunk_f(out_f, std::ptr::null(), 0), LSL_NO_ERROR);
            assert_eq!(
                lsl_push_chunk_ftn(out_f, std::ptr::null(), 0, std::ptr::null()),
                LSL_NO_ERROR
            );
            assert_eq!(
                lsl_push_chunk_f(out_f, std::ptr::null(), 2),
                LSL_ARGUMENT_ERROR
            );
            assert_eq!(
                lsl_push_chunk_f(std::ptr::null_mut(), std::ptr::null(), 0),
                LSL_ARGUMENT_ERROR
            );
            lsl_destroy_outlet(out_f);
            lsl_destroy_streaminfo(info_f);

            let info_s = lsl_create_streaminfo(
                b"CapiEmptyS\0".as_ptr() as *const c_char,
                b"Markers\0".as_ptr() as *const c_char,
                1,
                LSL_IRREGULAR_RATE,
                Format::String as c_int,
                b"capiemptys\0".as_ptr() as *const c_char,
            );
            let out_s = lsl_create_outlet(info_s, 0, 10);
            assert_eq!(lsl_push_chunk_str(out_s, std::ptr::null(), 0), LSL_NO_ERROR);
            assert_eq!(
                lsl_push_chunk_strtn(out_s, std::ptr::null(), 0, std::ptr::null()),
                LSL_NO_ERROR
            );
            assert_eq!(
                lsl_push_chunk_buf(out_s, std::ptr::null(), std::ptr::null(), 0),
                LSL_NO_ERROR
            );
            assert_eq!(
                lsl_push_chunk_buftn(
                    out_s,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                ),
                LSL_NO_ERROR
            );
            assert_eq!(
                lsl_push_chunk_str(out_s, std::ptr::null(), 1),
                LSL_ARGUMENT_ERROR
            );
            assert_eq!(
                lsl_push_chunk_buf(out_s, std::ptr::null(), std::ptr::null(), 1),
                LSL_ARGUMENT_ERROR
            );
            lsl_destroy_outlet(out_s);
            lsl_destroy_streaminfo(info_s);
        }
    }

    #[test]
    fn capi_create_streaminfo_validates_args_and_tracks_version_and_xml_rules() {
        unsafe {
            // Invalid arguments return NULL.
            assert!(lsl_create_streaminfo(
                std::ptr::null(),
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                std::ptr::null(),
            )
            .is_null());
            assert!(lsl_create_streaminfo(
                b"\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                1,
                100.0,
                Format::Float32 as c_int,
                std::ptr::null(),
            )
            .is_null());
            assert!(lsl_create_streaminfo(
                b"BadCh\0".as_ptr() as *const c_char,
                b"EEG\0".as_ptr() as *const c_char,
                -1,
                100.0,
                Format::Float32 as c_int,
                std::ptr::null(),
            )
            .is_null());
            for bad_rate in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert!(lsl_create_streaminfo(
                    b"BadRate\0".as_ptr() as *const c_char,
                    b"EEG\0".as_ptr() as *const c_char,
                    1,
                    bad_rate,
                    Format::Float32 as c_int,
                    std::ptr::null(),
                )
                .is_null());
            }
            for bad_fmt in [-1, 8, 99] {
                assert!(lsl_create_streaminfo(
                    b"BadFmt\0".as_ptr() as *const c_char,
                    b"EEG\0".as_ptr() as *const c_char,
                    1,
                    100.0,
                    bad_fmt,
                    std::ptr::null(),
                )
                .is_null());
            }

            // Boundary valid arguments succeed.
            let ok0 = lsl_create_streaminfo(
                b"OkZero\0".as_ptr() as *const c_char,
                std::ptr::null(),
                0,
                0.0,
                0,
                std::ptr::null(),
            );
            assert!(!ok0.is_null());
            assert_eq!(lsl_get_version(ok0), 110);
            assert_eq!(cstr(lsl_get_name(ok0)), "OkZero");
            let uid1 = cstr(lsl_reset_uid(ok0));
            assert!(!uid1.is_empty());
            assert_eq!(cstr(lsl_get_uid(ok0)), uid1);

            // XML rules: lsl_is_text(NULL) == 1, lsl_set_name on document root fails.
            assert_eq!(lsl_is_text(std::ptr::null_mut()), 1);
            let desc = lsl_get_desc(ok0);
            let info_node = lsl_parent(desc);
            let doc_root = lsl_parent(info_node);
            assert_eq!(
                lsl_set_name(doc_root, b"bad\0".as_ptr() as *const c_char),
                0
            );
            assert_eq!(cstr(lsl_name(doc_root)), "");

            // Owned XmlNode CStrings reflect mutations cleanly.
            let child = lsl_append_child(desc, b"k\0".as_ptr() as *const c_char);
            assert_eq!(cstr(lsl_name(child)), "k");
            assert_eq!(lsl_set_name(child, b"k2\0".as_ptr() as *const c_char), 1);
            assert_eq!(cstr(lsl_name(child)), "k2");
            lsl_append_child_value(
                desc,
                b"note\0".as_ptr() as *const c_char,
                b"v1\0".as_ptr() as *const c_char,
            );
            assert_eq!(
                cstr(lsl_child_value_n(desc, b"note\0".as_ptr() as *const c_char)),
                "v1"
            );
            assert_eq!(
                lsl_set_child_value(
                    desc,
                    b"note\0".as_ptr() as *const c_char,
                    b"v2\0".as_ptr() as *const c_char,
                ),
                1
            );
            assert_eq!(
                cstr(lsl_child_value_n(desc, b"note\0".as_ptr() as *const c_char)),
                "v2"
            );
            lsl_destroy_streaminfo(ok0);

            // lsl_get_version returns parsed XML version and 0 for NULL / invalid XML.
            assert_eq!(lsl_get_version(std::ptr::null_mut()), 0);
            let xml_v100 = b"<?xml version=\"1.0\"?><info><name>V100</name><type>EEG</type>\
                <channel_count>1</channel_count><channel_format>float32</channel_format>\
                <source_id>v100</source_id><nominal_srate>100</nominal_srate>\
                <version>1.000000000000000</version><created_at>0</created_at>\
                <uid>uid-v100</uid><session_id>default</session_id><hostname>h</hostname>\
                <v4address></v4address><v4data_port>0</v4data_port><v4service_port>0</v4service_port>\
                <v6address></v6address><v6data_port>0</v6data_port><v6service_port>0</v6service_port>\
                <desc /></info>\0";
            let from_xml = lsl_streaminfo_from_xml(xml_v100.as_ptr() as *const c_char);
            assert_eq!(lsl_get_version(from_xml), 100);
            lsl_destroy_streaminfo(from_xml);

            let bad_xml = lsl_streaminfo_from_xml(b"not xml\0".as_ptr() as *const c_char);
            assert_eq!(lsl_get_version(bad_xml), 0);
            lsl_destroy_streaminfo(bad_xml);
        }
    }
}
