//! Direct, read-only Accessibility access to the installed WeChat app.
//!
//! This module does not use AppleScript, keystroke synthesis, screenshot OCR,
//! database/cache access, injection, hooks, login-state forgery, or any
//! unofficial client protocol. Writes are limited to setting the composer text
//! through AX and pressing the verified Send button.

use std::collections::BTreeMap;
use std::ffi::{CString, c_char, c_double, c_int, c_long, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use emo_core::{DesktopConnectorState, DesktopFailure, DesktopReasonCode, SecretBytes};

use crate::config::WeChatDesktopConfig;
use crate::model::{
    DesktopUi, UiObservation, VisibleConversation, VisibleTarget, sanitize_ui_text, target_id_for,
};
#[cfg(test)]
use crate::readiness::positively_empty_after_send;
use crate::readiness::{
    AxReadiness, AxReadinessInput, AxTraversalStatus, ComposerStatus,
    evaluate as evaluate_readiness,
};

type CFTypeRef = *const c_void;
type CFAllocatorRef = CFTypeRef;
type CFStringRef = CFTypeRef;
type CFArrayRef = CFTypeRef;
type CFDictionaryRef = CFTypeRef;
type AXUIElementRef = CFTypeRef;
type AXError = c_int;
type Boolean = u8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrustStatus {
    Trusted,
    Denied,
    Unknown,
}

fn ax_trust_status() -> TrustStatus {
    if unsafe { AXIsProcessTrusted() } != 0 {
        TrustStatus::Trusted
    } else if std::env::var_os("EMO_WECHAT_DESKTOP_AX_DENIED").is_some() {
        TrustStatus::Denied
    } else {
        TrustStatus::Unknown
    }
}

const UTF8_ENCODING: u32 = 0x0800_0100;
const AX_VALUE_CG_POINT: u32 = 1;
const AX_VALUE_CG_SIZE: u32 = 2;
const AX_ACTION_PRESS: &str = "AXPress";
const MAX_NODES: usize = 8_000;
const MAX_DEPTH: usize = 18;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgPoint {
    x: c_double,
    y: c_double,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CgSize {
    width: c_double,
    height: c_double,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    origin: CgPoint,
    size: CgSize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CFRange {
    location: c_long,
    length: c_long,
}

unsafe extern "C" {
    fn CFRelease(value: CFTypeRef);
    fn CFRetain(value: CFTypeRef) -> CFTypeRef;
    fn CFStringCreateWithCString(
        alloc: CFAllocatorRef,
        text: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    #[cfg(test)]
    fn CFStringCreateWithCharacters(
        alloc: CFAllocatorRef,
        characters: *const u16,
        length: c_long,
    ) -> CFStringRef;
    fn CFStringGetLength(value: CFStringRef) -> c_long;
    fn CFStringGetCharacters(value: CFStringRef, range: CFRange, buffer: *mut u16);
    fn CFGetTypeID(value: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(array: CFArrayRef) -> c_long;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, index: c_long) -> CFTypeRef;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(value: CFTypeRef) -> Boolean;
    fn CFDictionaryGetValue(dictionary: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    fn CFURLCreateFromFileSystemRepresentation(
        alloc: CFAllocatorRef,
        buffer: *const u8,
        length: c_long,
        is_directory: Boolean,
    ) -> CFTypeRef;
    fn CFBundleCreate(alloc: CFAllocatorRef, bundle_url: CFTypeRef) -> CFTypeRef;
    fn CFBundleGetValueForInfoDictionaryKey(bundle: CFTypeRef, key: CFStringRef) -> CFTypeRef;
    fn CFBundleGetVersionNumber(bundle: CFTypeRef) -> u32;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> Boolean;
    fn AXUIElementCreateApplication(pid: c_int) -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXValueGetType(value: CFTypeRef) -> u32;
    fn AXValueGetValue(value: CFTypeRef, value_type: u32, destination: *mut c_void) -> Boolean;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
}

#[link(name = "proc")]
unsafe extern "C" {
    fn proc_listallpids(buffer: *mut c_void, buffer_size: c_int) -> c_int;
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffer_size: u32) -> c_int;
}

struct CfOwned(CFTypeRef);

impl CfOwned {
    fn owned(value: CFTypeRef) -> Option<Self> {
        if value.is_null() {
            None
        } else {
            Some(Self(value))
        }
    }

    fn retained(value: CFTypeRef) -> Option<Self> {
        if value.is_null() {
            None
        } else {
            let retained = unsafe { CFRetain(value) };
            Self::owned(retained)
        }
    }

    fn as_ref(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CFRelease(self.0);
            }
        }
    }
}

struct CfString(CfOwned);

impl CfString {
    fn new(value: &str) -> Option<Self> {
        let c_string = CString::new(value).ok()?;
        let pointer =
            unsafe { CFStringCreateWithCString(ptr::null(), c_string.as_ptr(), UTF8_ENCODING) };
        CfOwned::owned(pointer).map(Self)
    }

    #[cfg(test)]
    fn from_utf16(value: &[u16]) -> Option<Self> {
        let length = c_long::try_from(value.len()).ok()?;
        let pointer = unsafe { CFStringCreateWithCharacters(ptr::null(), value.as_ptr(), length) };
        CfOwned::owned(pointer).map(Self)
    }

    fn as_ref(&self) -> CFTypeRef {
        self.0.as_ref()
    }
}

fn cf_is(value: CFTypeRef, type_id_fn: unsafe extern "C" fn() -> usize) -> bool {
    if value.is_null() {
        return false;
    }
    unsafe { CFGetTypeID(value) == type_id_fn() }
}

fn cf_string(value: CFTypeRef) -> Option<String> {
    if !cf_is(value, CFStringGetTypeID) {
        return None;
    }
    unsafe {
        let length_c = CFStringGetLength(value);
        if length_c == 0 {
            // A zero-length CFString is positive evidence of an empty value.
            return Some(String::new());
        }
        if length_c < 0 {
            return None;
        }
        let length = usize::try_from(length_c).ok()?;
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(length).ok()?;
        buffer.resize(length, 0_u16);
        // Read exactly the CFString's UTF-16 length. Unlike a NUL-terminated
        // conversion, this preserves leading and embedded NUL characters so a
        // non-empty value can never be misclassified as positively empty.
        CFStringGetCharacters(
            value,
            CFRange {
                location: 0,
                length: length_c,
            },
            buffer.as_mut_ptr(),
        );
        String::from_utf16(&buffer).ok()
    }
}

fn ax_copy(element: AXUIElementRef, name: &str) -> Result<CfOwned, AXError> {
    let attribute = CfString::new(name).ok_or(AX_ERROR_ATTRIBUTE_UNSUPPORTED)?;
    let mut value = ptr::null();
    let error = unsafe { AXUIElementCopyAttributeValue(element, attribute.as_ref(), &mut value) };
    if error == AX_ERROR_SUCCESS {
        CfOwned::owned(value).ok_or(error)
    } else {
        if !value.is_null() {
            unsafe {
                CFRelease(value);
            }
        }
        Err(error)
    }
}

const AX_ERROR_SUCCESS: AXError = 0;
const AX_ERROR_ATTRIBUTE_UNSUPPORTED: AXError = -25205;

fn ax_string(element: AXUIElementRef, name: &str) -> Option<String> {
    let value = ax_copy(element, name).ok()?;
    cf_string(value.as_ref())
}

fn ax_boolean(element: AXUIElementRef, name: &str) -> Option<bool> {
    let value = ax_copy(element, name).ok()?;
    if cf_is(value.as_ref(), CFBooleanGetTypeID) {
        Some(unsafe { CFBooleanGetValue(value.as_ref()) != 0 })
    } else {
        None
    }
}

/// Copies an AX array into owned references. Every element is retained before
/// the owning array is released; the previous version returned borrowed
/// pointers that became invalid when this function returned.
fn ax_array(element: AXUIElementRef, name: &str) -> Result<Vec<CfOwned>, DesktopFailure> {
    let value = ax_copy(element, name).map_err(|_| tree_unavailable())?;
    if !cf_is(value.as_ref(), CFArrayGetTypeID) {
        return Err(tree_unavailable());
    }
    let count = unsafe { CFArrayGetCount(value.as_ref()) };
    if count <= 0 {
        return Ok(Vec::new());
    }
    let count = usize::try_from(count).map_err(|_| tree_unavailable())?;
    let mut children = Vec::with_capacity(count);
    for index in 0..count {
        let child = unsafe { CFArrayGetValueAtIndex(value.as_ref(), index as c_long) };
        children.push(CfOwned::retained(child).ok_or_else(tree_unavailable)?);
    }
    Ok(children)
}

/// Internal AX error used when a child array cannot be retained completely.
/// AX has no public error constant for this malformed-value case.
const CHILD_ENUMERATION_FAILED: AXError = -1;

/// `AXChildren` being unsupported is positive evidence that an element is a
/// leaf. Every other failure, including a malformed array or null child, makes
/// the traversal incomplete and therefore fails readiness closed.
fn ax_children(element: AXUIElementRef) -> Result<Vec<CfOwned>, AXError> {
    let value = ax_copy(element, "AXChildren")?;
    if !cf_is(value.as_ref(), CFArrayGetTypeID) {
        return Err(CHILD_ENUMERATION_FAILED);
    }
    let count = unsafe { CFArrayGetCount(value.as_ref()) };
    if count < 0 {
        return Err(CHILD_ENUMERATION_FAILED);
    }
    let count = usize::try_from(count).map_err(|_| CHILD_ENUMERATION_FAILED)?;
    let mut children = Vec::with_capacity(count);
    for index in 0..count {
        let child = unsafe { CFArrayGetValueAtIndex(value.as_ref(), index as c_long) };
        children.push(CfOwned::retained(child).ok_or(CHILD_ENUMERATION_FAILED)?);
    }
    Ok(children)
}

fn tree_unavailable() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::AccessibilityTreeUnavailable,
    )
}

fn ui_structure_unrecognized() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::UiStructureUnrecognized,
    )
}

fn no_active_conversation() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::NoActiveConversation,
    )
}

fn active_target_mismatch() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::ActiveTargetMismatch,
    )
}

fn unstable_target_identity() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::UnstableTargetIdentity,
    )
}

fn draft_mismatch() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::DraftMismatch,
    )
}

/// Gate every draft write on positive, readable composer evidence from the
/// same observation. The closure is never invoked for absent, unreadable, or
/// ambiguous evidence, and the returned failures contain metadata only.
fn with_readable_composer<T>(
    status: ComposerStatus,
    action: impl FnOnce() -> Result<T, DesktopFailure>,
) -> Result<T, DesktopFailure> {
    match status {
        ComposerStatus::Empty | ComposerStatus::NonEmpty => action(),
        ComposerStatus::Absent => Err(no_active_conversation()),
        ComposerStatus::Unreadable => Err(draft_mismatch()),
        ComposerStatus::Ambiguous => Err(ui_structure_unrecognized()),
    }
}

/// A readable non-empty draft may only be replaced by the exact same bytes;
/// otherwise the write is an overwrite and must be refused. NUL-containing
/// values therefore cannot become overwrite permission through truncation.
fn draft_is_replaceable(current: &str, body: &[u8]) -> bool {
    current.is_empty() || current.as_bytes() == body
}

fn ax_frame(element: AXUIElementRef) -> Option<Rect> {
    let position = ax_copy(element, "AXPosition").ok()?;
    let size = ax_copy(element, "AXSize").ok()?;
    let mut origin = CgPoint::default();
    let mut dimensions = CgSize::default();
    unsafe {
        if AXValueGetType(position.as_ref()) != AX_VALUE_CG_POINT
            || AXValueGetValue(
                position.as_ref(),
                AX_VALUE_CG_POINT,
                (&mut origin as *mut CgPoint).cast(),
            ) == 0
            || AXValueGetType(size.as_ref()) != AX_VALUE_CG_SIZE
            || AXValueGetValue(
                size.as_ref(),
                AX_VALUE_CG_SIZE,
                (&mut dimensions as *mut CgSize).cast(),
            ) == 0
        {
            return None;
        }
    }
    Some(Rect {
        origin,
        size: dimensions,
    })
}

#[derive(Default)]
struct Node {
    element: Option<CfOwned>,
    role: String,
    title: Option<String>,
    value: Option<String>,
    description: Option<String>,
    identifier: Option<String>,
    frame: Option<Rect>,
    selected: bool,
    enabled: bool,
    children: Vec<Node>,
}

trait TraversalElement: Sized {
    type Node;

    fn children(&mut self) -> Result<Vec<Self>, AXError>;
    fn into_node(self) -> Self::Node;
    fn empty_node() -> Self::Node;
    fn push_child(node: &mut Self::Node, child: Self::Node);
}

fn node_from_element(element: CfOwned) -> Node {
    let role = ax_string(element.as_ref(), "AXRole").unwrap_or_default();
    Node {
        role,
        title: ax_string(element.as_ref(), "AXTitle"),
        value: ax_string(element.as_ref(), "AXValue"),
        description: ax_string(element.as_ref(), "AXDescription"),
        identifier: ax_string(element.as_ref(), "AXIdentifier"),
        frame: ax_frame(element.as_ref()),
        selected: ax_boolean(element.as_ref(), "AXSelected").unwrap_or(false),
        enabled: ax_boolean(element.as_ref(), "AXEnabled").unwrap_or(false),
        children: Vec::new(),
        element: Some(element),
    }
}

impl TraversalElement for CfOwned {
    type Node = Node;

    fn children(&mut self) -> Result<Vec<Self>, AXError> {
        match ax_children(self.as_ref()) {
            Ok(children) => Ok(children),
            Err(AX_ERROR_ATTRIBUTE_UNSUPPORTED) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn into_node(self) -> Self::Node {
        node_from_element(self)
    }

    fn empty_node() -> Self::Node {
        Node::default()
    }

    fn push_child(node: &mut Self::Node, child: Self::Node) {
        node.children.push(child);
    }
}

/// Build a bounded tree and report completeness explicitly. Exhaustion and
/// child-enumeration failures never masquerade as leaf nodes.
fn build_tree<E: TraversalElement>(
    mut element: E,
    depth: usize,
    remaining: &mut usize,
) -> (E::Node, AxTraversalStatus) {
    if depth > MAX_DEPTH {
        return (E::empty_node(), AxTraversalStatus::DepthExhausted);
    }
    if *remaining == 0 {
        return (E::empty_node(), AxTraversalStatus::NodeBudgetExhausted);
    }
    *remaining -= 1;
    let children = match element.children() {
        Ok(children) => children,
        Err(_) => {
            return (
                element.into_node(),
                AxTraversalStatus::ChildEnumerationFailed,
            );
        }
    };
    let mut node = element.into_node();
    for child in children {
        let (child, status) = build_tree(child, depth + 1, remaining);
        E::push_child(&mut node, child);
        if status != AxTraversalStatus::Complete {
            return (node, status);
        }
    }
    (node, AxTraversalStatus::Complete)
}

fn build_node(element: CfOwned, depth: usize, remaining: &mut usize) -> (Node, AxTraversalStatus) {
    build_tree(element, depth, remaining)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockState {
    Locked,
    Unlocked,
    Unknown,
}

/// Reports `Unknown` when the session dictionary cannot be read, and `evaluate`
/// treats that as blocked. A missing `CGSSessionScreenIsLocked` key means the
/// screen is not locked: macOS only populates it while locked. A key that is
/// present but not a boolean is also unknown rather than assumed unlocked.
fn screen_lock_state() -> LockState {
    let dictionary = unsafe { CGSessionCopyCurrentDictionary() };
    let Some(dictionary) = CfOwned::owned(dictionary) else {
        return LockState::Unknown;
    };
    let Some(key) = CfString::new("CGSSessionScreenIsLocked") else {
        return LockState::Unknown;
    };
    let value = unsafe { CFDictionaryGetValue(dictionary.as_ref(), key.as_ref()) };
    if value.is_null() {
        return LockState::Unlocked;
    }
    if !cf_is(value, CFBooleanGetTypeID) {
        return LockState::Unknown;
    }
    if unsafe { CFBooleanGetValue(value) != 0 } {
        LockState::Locked
    } else {
        LockState::Unlocked
    }
}

fn pid_path(pid: c_int) -> Option<PathBuf> {
    let mut buffer = [0_u8; 4096];
    let length = unsafe { proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        return None;
    }
    let path = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr().cast::<c_char>()) };
    path.to_str().ok().map(PathBuf::from)
}

fn main_process_command(app_path: &Path) -> Option<&'static str> {
    let name = app_path.file_stem()?.to_str()?;
    if name.eq_ignore_ascii_case("WeChatAppEx") {
        Some("WeChatAppEx")
    } else if name.eq_ignore_ascii_case("WeChat") {
        Some("WeChat")
    } else {
        None
    }
}

/// Return only the principal app executable. WeChat also launches nested
/// helpers under `Contents/MacOS`; they must never be confused with the main
/// app because only the main process owns the AX conversation window.
fn running_pid(app_path: &Path) -> Option<c_int> {
    let canonical = app_path.canonicalize().ok()?;
    let executable_root = canonical.join("Contents/MacOS");
    let main_command = main_process_command(app_path)?;
    let count = unsafe { proc_listallpids(ptr::null_mut(), 0) };
    if count <= 0 {
        return None;
    }
    let mut pids = vec![0_i32; count as usize * 2];
    let used = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as c_int) };
    for pid in pids.into_iter().take(used.max(0) as usize) {
        if pid <= 0 {
            continue;
        }
        let Some(path) = pid_path(pid) else {
            continue;
        };
        if path.parent() == Some(executable_root.as_path())
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(main_command))
        {
            return Some(pid);
        }
    }
    None
}

fn bundle_version(app_path: &Path) -> Option<String> {
    let c_string = CString::new(app_path.as_os_str().as_bytes()).ok()?;
    let url = CfOwned::owned(unsafe {
        CFURLCreateFromFileSystemRepresentation(
            ptr::null(),
            c_string.as_ptr().cast::<u8>(),
            c_string.as_bytes().len() as c_long,
            0,
        )
    })?;
    let bundle = CfOwned::owned(unsafe { CFBundleCreate(ptr::null(), url.as_ref()) })?;
    let key = CfString::new("CFBundleShortVersionString")?;
    let value = unsafe { CFBundleGetValueForInfoDictionaryKey(bundle.as_ref(), key.as_ref()) };
    if let Some(version) = cf_string(value) {
        return Some(version);
    }
    let number = unsafe { CFBundleGetVersionNumber(bundle.as_ref()) };
    if number == 0 {
        return None;
    }
    Some(format!(
        "{}.{}.{}",
        (number >> 16) & 0xff,
        (number >> 8) & 0xff,
        number & 0xff
    ))
}

/// The client-supplied AX identifier, never a display label. Conversations
/// without one cannot be sent to safely because a lookalike can copy a name.
fn first_identity(node: &Node) -> Option<String> {
    // Only the row's own identifier is trusted. Child identifiers are often
    // shared role names and would make lookalike rows collide again.
    node.identifier
        .as_deref()
        .and_then(|value| sanitize_ui_text(value, 256))
}

fn first_text(node: &Node) -> Option<String> {
    if let Some(text) = node
        .title
        .as_deref()
        .and_then(|value| sanitize_ui_text(value, 256))
    {
        return Some(text);
    }
    if let Some(text) = node
        .value
        .as_deref()
        .and_then(|value| sanitize_ui_text(value, 256))
    {
        return Some(text);
    }
    if let Some(text) = node
        .description
        .as_deref()
        .and_then(|value| sanitize_ui_text(value, 256))
    {
        return Some(text);
    }
    for child in &node.children {
        if let Some(text) = first_text(child) {
            return Some(text);
        }
    }
    None
}

/// Collect rows only when their own readable frame is in the sidebar or a
/// readable sidebar ancestor supplies positive geometry. A frameless row with
/// no such ancestry is ambiguous; silently ignoring it could hide a main-pane
/// row and let a partial sidebar satisfy readiness.
fn collect_rows<'a>(
    node: &'a Node,
    split_x: f64,
    inherited_sidebar: bool,
    rows: &mut Vec<&'a Node>,
) -> Result<(), DesktopFailure> {
    let own_sidebar_evidence = node
        .frame
        .map(|frame| frame.origin.x + frame.size.width / 2.0 < split_x);
    let is_row = node.role == "AXRow" || node.role == "AXOutlineRow";
    if is_row {
        match own_sidebar_evidence {
            Some(true) => rows.push(node),
            Some(false) => {}
            None if inherited_sidebar => rows.push(node),
            None => return Err(ui_structure_unrecognized()),
        }
    }
    let child_inherits_sidebar = own_sidebar_evidence.unwrap_or(inherited_sidebar);
    for child in &node.children {
        collect_rows(child, split_x, child_inherits_sidebar, rows)?;
    }
    Ok(())
}

fn collect_input<'a>(node: &'a Node, window: Rect, split_x: f64, inputs: &mut Vec<&'a Node>) {
    let is_input = node.role == "AXTextArea" || node.role == "AXTextField";
    let in_main = node.frame.is_some_and(|frame| {
        frame.origin.x + frame.size.width / 2.0 >= split_x
            && frame.origin.y >= window.origin.y + window.size.height * 0.45
    });
    if is_input && in_main {
        inputs.push(node);
    }
    for child in &node.children {
        collect_input(child, window, split_x, inputs);
    }
}

fn input_area(node: &Node) -> f64 {
    node.frame
        .map_or(0.0, |frame| frame.size.width * frame.size.height)
}

fn collect_send_buttons<'a>(
    node: &'a Node,
    window: Rect,
    split_x: f64,
    buttons: &mut Vec<&'a Node>,
) {
    if node.role == "AXButton" && node.enabled {
        let in_main = node.frame.is_some_and(|frame| {
            frame.origin.x + frame.size.width / 2.0 >= split_x
                && frame.origin.y >= window.origin.y + window.size.height * 0.45
        });
        let text = first_text(node).unwrap_or_default();
        if in_main && matches!(text.trim().to_ascii_lowercase().as_str(), "send" | "发送") {
            buttons.push(node);
        }
    }
    for child in &node.children {
        collect_send_buttons(child, window, split_x, buttons);
    }
}

fn message_is_send_control(node: &Node) -> bool {
    if node.role != "AXButton" {
        return false;
    }
    node.title
        .as_deref()
        .or(node.value.as_deref())
        .or(node.description.as_deref())
        .and_then(|value| sanitize_ui_text(value, 256))
        .is_some_and(|text| matches!(text.trim().to_ascii_lowercase().as_str(), "send" | "发送"))
}

fn collect_message_text(
    node: &Node,
    window: Rect,
    split_x: f64,
    bottom: f64,
    output: &mut Vec<(f64, f64, String)>,
) {
    if node.role == "AXStaticText"
        && !message_is_send_control(node)
        && let Some(frame) = node.frame
    {
        let text = node
            .value
            .as_deref()
            .or(node.title.as_deref())
            .and_then(|value| sanitize_ui_text(value, 32_768));
        if let Some(text) = text
            && frame.origin.x + frame.size.width / 2.0 >= split_x
            && frame.origin.y >= window.origin.y
            && frame.origin.y <= bottom
        {
            output.push((frame.origin.y, frame.origin.x, text));
        }
    }
    for child in &node.children {
        collect_message_text(child, window, split_x, bottom, output);
    }
}

fn composer_status(inputs: &[&Node], input: Option<&Node>) -> ComposerStatus {
    if inputs.is_empty() {
        return ComposerStatus::Absent;
    }
    if inputs.len() != 1 || input.is_none() {
        return ComposerStatus::Ambiguous;
    }
    match input.and_then(|node| node.value.as_deref()) {
        Some("") => ComposerStatus::Empty,
        Some(_) => ComposerStatus::NonEmpty,
        None => ComposerStatus::Unreadable,
    }
}

fn count_nodes(node: &Node) -> usize {
    1 + node.children.iter().map(count_nodes).sum::<usize>()
}

fn analyze(window: &Node) -> Result<UiObservation, DesktopFailure> {
    let frame = window.frame.ok_or_else(ui_structure_unrecognized)?;
    if frame.size.width < 100.0 || frame.size.height < 100.0 {
        return Err(ui_structure_unrecognized());
    }
    let split_x = frame.origin.x + (frame.size.width * 0.42).min(360.0);
    let mut rows = Vec::new();
    collect_rows(window, split_x, false, &mut rows)?;
    if rows.is_empty() {
        return Err(ui_structure_unrecognized());
    }

    let mut targets = Vec::new();
    for row in &rows {
        if let Some(label) = first_text(row) {
            let identity = first_identity(row);
            targets.push(VisibleTarget {
                target_id: target_id_for(&label, identity.as_deref()),
                label,
                identity,
            });
        }
    }
    let mut by_id = BTreeMap::<String, usize>::new();
    for target in &targets {
        let count = by_id.entry(target.target_id.clone()).or_insert(0);
        *count += 1;
    }
    if by_id.values().any(|count| *count > 1) {
        // Two visible rows with the same UI identity are ambiguous. Fail
        // closed rather than allowing a send to the wrong conversation.
        return Err(ui_structure_unrecognized());
    }
    let mut identities = BTreeMap::<&str, usize>::new();
    for target in &targets {
        if let Some(identity) = target.identity.as_deref() {
            *identities.entry(identity).or_insert(0) += 1;
        }
    }
    if identities.values().any(|count| *count > 1) {
        // An identifier shared by different visible conversations is a role
        // name, not a stable conversation identity. It cannot defend against
        // a lookalike, so do not advertise it as safe to send to.
        return Err(ui_structure_unrecognized());
    }

    let selected: Vec<_> = rows.iter().filter(|row| row.selected).collect();
    if selected.len() > 1 {
        return Err(ui_structure_unrecognized());
    }

    let mut inputs = Vec::new();
    collect_input(window, frame, split_x, &mut inputs);
    inputs.sort_by(|left, right| {
        input_area(right)
            .total_cmp(&input_area(left))
            .then_with(|| {
                right
                    .frame
                    .map_or(0.0, |frame| frame.origin.y)
                    .total_cmp(&left.frame.map_or(0.0, |frame| frame.origin.y))
            })
    });
    let input = inputs.first().copied();
    let observed_composer_status = composer_status(&inputs, input);

    let mut send_buttons = Vec::new();
    collect_send_buttons(window, frame, split_x, &mut send_buttons);
    let send_available = send_buttons.len() == 1;

    let active = if let Some(row) = selected.first() {
        let Some(label) = first_text(row) else {
            return Err(ui_structure_unrecognized());
        };
        let identity = first_identity(row);
        let mut message_items = Vec::new();
        let bottom = input
            .and_then(|node| node.frame)
            .map_or(frame.origin.y + frame.size.height * 0.8, |input_frame| {
                input_frame.origin.y
            });
        collect_message_text(window, frame, split_x, bottom, &mut message_items);
        message_items.sort_by(|left, right| {
            left.0
                .total_cmp(&right.0)
                .then_with(|| left.1.total_cmp(&right.1))
        });
        let messages: Vec<_> = message_items
            .into_iter()
            .map(|(_, _, text)| text)
            .filter(|text| text != &label && !matches!(text.trim(), "send" | "发送"))
            .take(500)
            .map(SecretBytes::from_text)
            .collect();
        let target_id = target_id_for(&label, identity.as_deref());
        Some(VisibleConversation {
            target_id,
            label: label.clone(),
            identity,
            messages,
            draft: input
                .and_then(|node| node.value.clone())
                .filter(|_| {
                    matches!(
                        observed_composer_status,
                        ComposerStatus::Empty | ComposerStatus::NonEmpty
                    )
                })
                .map(SecretBytes::from_text)
                .unwrap_or_else(|| SecretBytes::from_text("")),
            send_control_available: send_available,
        })
    } else {
        None
    };

    Ok(UiObservation {
        state: DesktopConnectorState::Ready,
        reason: DesktopReasonCode::None,
        app_version: None,
        locked: false,
        trusted: true,
        app_running: true,
        traversal: AxTraversalStatus::Complete,
        node_count: count_nodes(window),
        visible_row_count: rows.len(),
        composer_status: observed_composer_status,
        send_control_count: send_buttons.len(),
        conversations: targets,
        active,
    })
}

struct Evaluated {
    observation: UiObservation,
    window: Option<Node>,
    pid: Option<c_int>,
    locked: bool,
    trusted: bool,
}

pub struct MacDesktopUi {
    app_path: PathBuf,
    supported_version_prefix: String,
}

impl MacDesktopUi {
    pub fn new(config: &WeChatDesktopConfig) -> Self {
        Self {
            app_path: config.app_path().to_path_buf(),
            supported_version_prefix: config.supported_version_prefix().to_owned(),
        }
    }

    fn active_window(application: AXUIElementRef) -> Result<CfOwned, DesktopFailure> {
        let windows = ax_array(application, "AXWindows")?;
        let mut candidates = Vec::new();
        for window in windows {
            if ax_boolean(window.as_ref(), "AXMinimized").unwrap_or(false) {
                continue;
            }
            let role = ax_string(window.as_ref(), "AXRole");
            if role.as_deref() != Some("AXWindow") {
                continue;
            }
            candidates.push(window);
        }
        match candidates.len() {
            1 => Ok(candidates.pop().unwrap()),
            0 => Err(tree_unavailable()),
            // More than one live window is ambiguous: do not guess which one
            // owns the conversation list or composer.
            _ => Err(ui_structure_unrecognized()),
        }
    }

    fn evaluate(&self) -> Evaluated {
        let lock = screen_lock_state();
        if lock != LockState::Unlocked {
            let reason = if lock == LockState::Locked {
                DesktopReasonCode::ScreenLocked
            } else {
                // Fail closed: an unreadable lock state must not be treated as
                // an unlocked session.
                DesktopReasonCode::LockStateUnknown
            };
            return Evaluated {
                observation: UiObservation::blocked_with_context(
                    DesktopConnectorState::Locked,
                    reason,
                    None,
                    true,
                    false,
                    false,
                    0,
                    AxTraversalStatus::NotAttempted,
                ),
                window: None,
                pid: None,
                locked: true,
                trusted: false,
            };
        }
        let trust = ax_trust_status();
        if trust != TrustStatus::Trusted {
            let reason = if trust == TrustStatus::Denied {
                DesktopReasonCode::AccessibilityPermissionDenied
            } else {
                DesktopReasonCode::AccessibilityPermissionUnknown
            };
            return Evaluated {
                observation: UiObservation::blocked_with_context(
                    DesktopConnectorState::NeedsPermission,
                    reason,
                    None,
                    false,
                    false,
                    false,
                    0,
                    AxTraversalStatus::NotAttempted,
                ),
                window: None,
                pid: None,
                locked: false,
                trusted: trust == TrustStatus::Trusted,
            };
        }
        let Some(pid) = running_pid(&self.app_path) else {
            return Evaluated {
                observation: UiObservation::blocked_with_context(
                    DesktopConnectorState::AppNotRunning,
                    DesktopReasonCode::AppNotRunning,
                    None,
                    false,
                    true,
                    false,
                    0,
                    AxTraversalStatus::NotAttempted,
                ),
                window: None,
                pid: None,
                locked: false,
                trusted: true,
            };
        };
        let version = bundle_version(&self.app_path);
        let Some(version) = version else {
            return Evaluated {
                observation: UiObservation::blocked_with_context(
                    DesktopConnectorState::UnsupportedVersion,
                    DesktopReasonCode::VersionUnknown,
                    None,
                    false,
                    true,
                    true,
                    0,
                    AxTraversalStatus::NotAttempted,
                ),
                window: None,
                pid: Some(pid),
                locked: false,
                trusted: true,
            };
        };
        if !version.starts_with(&self.supported_version_prefix) {
            return Evaluated {
                observation: UiObservation::blocked_with_context(
                    DesktopConnectorState::UnsupportedVersion,
                    DesktopReasonCode::UnsupportedAppVersion,
                    Some(version),
                    false,
                    true,
                    true,
                    0,
                    AxTraversalStatus::NotAttempted,
                ),
                window: None,
                pid: Some(pid),
                locked: false,
                trusted: true,
            };
        }

        type EvaluationError = (DesktopFailure, AxTraversalStatus, usize);
        let result = (|| -> Result<(UiObservation, Node), EvaluationError> {
            let application = CfOwned::owned(unsafe { AXUIElementCreateApplication(pid) })
                .ok_or_else(|| (tree_unavailable(), AxTraversalStatus::NotAttempted, 0))?;
            let window_element = Self::active_window(application.as_ref())
                .map_err(|failure| (failure, AxTraversalStatus::NotAttempted, 0))?;
            let mut remaining = MAX_NODES;
            let (window, traversal) = build_node(window_element, 0, &mut remaining);
            let node_count = count_nodes(&window);
            if traversal != AxTraversalStatus::Complete {
                return Err((tree_unavailable(), traversal, node_count));
            }
            let mut observation = analyze(&window)
                .map_err(|failure| (failure, AxTraversalStatus::Complete, node_count))?;
            observation.app_version = Some(version.clone());
            Ok((observation, window))
        })();
        match result {
            Ok((observation, window)) => Evaluated {
                observation,
                window: Some(window),
                pid: Some(pid),
                locked: false,
                trusted: true,
            },
            Err((failure, traversal, node_count)) => Evaluated {
                observation: UiObservation::blocked_with_context(
                    failure.state,
                    failure.reason,
                    Some(version),
                    false,
                    true,
                    true,
                    node_count,
                    traversal,
                ),
                window: None,
                pid: Some(pid),
                locked: false,
                trusted: true,
            },
        }
    }

    fn window_geometry(root: &Node) -> Result<(Rect, f64), DesktopFailure> {
        let frame = root.frame.ok_or_else(ui_structure_unrecognized)?;
        let split_x = frame.origin.x + (frame.size.width * 0.42).min(360.0);
        Ok((frame, split_x))
    }

    fn find_input_in(root: &Node, frame: Rect, split_x: f64) -> Result<CfOwned, DesktopFailure> {
        let mut inputs = Vec::new();
        collect_input(root, frame, split_x, &mut inputs);
        let node = inputs
            .into_iter()
            .max_by(|left, right| {
                input_area(left)
                    .total_cmp(&input_area(right))
                    .then_with(|| {
                        left.frame
                            .map_or(0.0, |frame| frame.origin.y)
                            .total_cmp(&right.frame.map_or(0.0, |frame| frame.origin.y))
                    })
            })
            .ok_or(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            ))?;
        node.element
            .as_ref()
            .and_then(|element| CfOwned::retained(element.as_ref()))
            .ok_or(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            ))
    }

    fn find_send_button_in(
        root: &Node,
        frame: Rect,
        split_x: f64,
    ) -> Result<CfOwned, DesktopFailure> {
        let mut buttons = Vec::new();
        collect_send_buttons(root, frame, split_x, &mut buttons);
        if buttons.len() != 1 {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            ));
        }
        buttons[0]
            .element
            .as_ref()
            .and_then(|element| CfOwned::retained(element.as_ref()))
            .ok_or(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            ))
    }

    /// Re-reads live `AXSelected` on the retained row elements and requires
    /// exactly the expected conversation (label + client identity) to be
    /// selected. This runs immediately before a write or press so a user
    /// switching chats between the observation and the action fails closed.
    fn selection_matches(root: &Node, split_x: f64, label: &str, identity: Option<&str>) -> bool {
        let mut rows = Vec::new();
        if collect_rows(root, split_x, false, &mut rows).is_err() {
            return false;
        }
        let selected: Vec<_> = rows
            .into_iter()
            .filter(|row| {
                row.element
                    .as_ref()
                    .and_then(|element| ax_boolean(element.as_ref(), "AXSelected"))
                    .unwrap_or(false)
            })
            .collect();
        if selected.len() != 1 {
            return false;
        }
        let row = selected[0];
        first_text(row).as_deref() == Some(label) && first_identity(row).as_deref() == identity
    }

    fn live_draft(input: &CfOwned) -> Option<String> {
        ax_string(input.as_ref(), "AXValue")
    }

    fn set_draft_in_snapshot(
        &self,
        evaluated: &Evaluated,
        target_id: &str,
        body: &SecretBytes,
    ) -> Result<(), DesktopFailure> {
        let active = evaluated
            .observation
            .active
            .as_ref()
            .ok_or_else(no_active_conversation)?;
        if active.target_id != target_id {
            return Err(active_target_mismatch());
        }
        if active.identity.is_none() {
            return Err(unstable_target_identity());
        }
        let window = evaluated.window.as_ref().ok_or_else(tree_unavailable)?;
        let (frame, split_x) = Self::window_geometry(window)?;
        if !Self::selection_matches(window, split_x, &active.label, active.identity.as_deref()) {
            return Err(active_target_mismatch());
        }
        let input = Self::find_input_in(window, frame, split_x)?;
        let text = std::str::from_utf8(body.as_bytes()).map_err(|_| {
            DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::InternalError,
            )
        })?;
        let current = Self::live_draft(&input).ok_or_else(draft_mismatch)?;
        if !draft_is_replaceable(&current, body.as_bytes()) {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DraftNotEmpty,
            ));
        }
        let value = CfString::new(text).ok_or_else(draft_mismatch)?;
        let attribute = CfString::new("AXValue").ok_or_else(draft_mismatch)?;
        let error = unsafe {
            AXUIElementSetAttributeValue(input.as_ref(), attribute.as_ref(), value.as_ref())
        };
        if error == AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(draft_mismatch())
        }
    }

    fn clear_draft_in_snapshot(
        &self,
        evaluated: &Evaluated,
        target_id: &str,
    ) -> Result<(), DesktopFailure> {
        let active = evaluated
            .observation
            .active
            .as_ref()
            .ok_or_else(no_active_conversation)?;
        if active.target_id != target_id {
            return Err(active_target_mismatch());
        }
        if active.identity.is_none() {
            return Err(unstable_target_identity());
        }
        let window = evaluated.window.as_ref().ok_or_else(tree_unavailable)?;
        let (frame, split_x) = Self::window_geometry(window)?;
        if !Self::selection_matches(window, split_x, &active.label, active.identity.as_deref()) {
            return Err(active_target_mismatch());
        }
        let input = Self::find_input_in(window, frame, split_x)?;
        // Clearing is also a draft write. Require a fresh readable value rather
        // than treating an absent or unreadable AXValue as permission to erase.
        Self::live_draft(&input).ok_or_else(draft_mismatch)?;
        let value = CfString::new("").ok_or_else(draft_mismatch)?;
        let attribute = CfString::new("AXValue").ok_or_else(draft_mismatch)?;
        let error = unsafe {
            AXUIElementSetAttributeValue(input.as_ref(), attribute.as_ref(), value.as_ref())
        };
        if error == AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(draft_mismatch())
        }
    }
}

impl DesktopUi for MacDesktopUi {
    fn observe(&self) -> UiObservation {
        self.evaluate().observation
    }

    fn set_draft(&self, target_id: &str, body: &SecretBytes) -> Result<(), DesktopFailure> {
        let evaluated = self.evaluate();
        if evaluated.observation.state != DesktopConnectorState::Ready {
            return Err(evaluated.observation.failure());
        }
        with_readable_composer(evaluated.observation.composer_status, || {
            self.set_draft_in_snapshot(&evaluated, target_id, body)
        })
    }

    fn click_send(
        &self,
        target_id: &str,
        expected_draft: &SecretBytes,
    ) -> Result<(), DesktopFailure> {
        let evaluated = self.evaluate();
        if evaluated.observation.state != DesktopConnectorState::Ready {
            return Err(evaluated.observation.failure());
        }
        let active = evaluated
            .observation
            .active
            .as_ref()
            .ok_or_else(no_active_conversation)?;
        if active.target_id != target_id {
            return Err(active_target_mismatch());
        }
        if active.identity.is_none() {
            return Err(unstable_target_identity());
        }
        if !active.send_control_available {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            ));
        }
        if active.draft.as_bytes() != expected_draft.as_bytes() {
            return Err(draft_mismatch());
        }
        let window = evaluated.window.as_ref().ok_or_else(tree_unavailable)?;
        let (frame, split_x) = Self::window_geometry(window)?;
        if !Self::selection_matches(window, split_x, &active.label, active.identity.as_deref()) {
            return Err(active_target_mismatch());
        }
        // Re-read the live composer and bind the button to this same tree.
        // These checks run immediately before the press, so a conversation
        // switch between the caller's observation and this action fails closed.
        let input = Self::find_input_in(window, frame, split_x)?;
        if Self::live_draft(&input).as_deref().map(str::as_bytes) != Some(expected_draft.as_bytes())
        {
            return Err(draft_mismatch());
        }
        let button = Self::find_send_button_in(window, frame, split_x)?;
        let action = CfString::new(AX_ACTION_PRESS).ok_or_else(|| {
            DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            )
        })?;
        let error = unsafe { AXUIElementPerformAction(button.as_ref(), action.as_ref()) };
        if error == AX_ERROR_SUCCESS {
            Ok(())
        } else {
            Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            ))
        }
    }

    fn clear_draft(&self, target_id: &str) -> Result<(), DesktopFailure> {
        let evaluated = self.evaluate();
        if evaluated.observation.state != DesktopConnectorState::Ready {
            return Err(evaluated.observation.failure());
        }
        with_readable_composer(evaluated.observation.composer_status, || {
            self.clear_draft_in_snapshot(&evaluated, target_id)
        })
    }
}

/// Metadata-only live probe result. It intentionally contains no AX strings.
#[derive(Debug, serde::Serialize)]
pub struct MacProbeReport {
    pub state: DesktopConnectorState,
    pub reason: DesktopReasonCode,
    pub locked: bool,
    pub trusted: bool,
    pub app_running: bool,
    /// PID of the principal app process selected for AX access. This is not a
    /// nested helper PID.
    pub pid: Option<i32>,
    pub process_selection: String,
    pub app_version: Option<String>,
    pub traversal: AxTraversalStatus,
    pub node_count: usize,
    pub roles: BTreeMap<String, usize>,
    pub max_title_len: usize,
    pub max_value_len: usize,
    pub visible_row_count: usize,
    pub conversation_count: usize,
    pub identity_count: usize,
    pub selected_count: usize,
    pub active_label_len: usize,
    pub message_count: usize,
    pub message_len_min: Option<usize>,
    pub message_len_max: Option<usize>,
    pub composer_status: ComposerStatus,
    pub draft_len: usize,
    pub send_controls: usize,
    /// Metadata-only structural diagnostics; not host isolation evidence.
    pub readiness: AxReadiness,
}

fn count_roles(node: &Node, roles: &mut BTreeMap<String, usize>) -> (usize, usize, usize) {
    let role = if node.role.is_empty() {
        "<unknown>"
    } else {
        node.role.as_str()
    };
    *roles.entry(role.to_owned()).or_insert(0) += 1;
    let mut count = 1;
    let mut max_title = node.title.as_ref().map_or(0, String::len);
    let mut max_value = node.value.as_ref().map_or(0, String::len);
    for child in &node.children {
        let (child_count, child_title, child_value) = count_roles(child, roles);
        count += child_count;
        max_title = max_title.max(child_title);
        max_value = max_value.max(child_value);
    }
    (count, max_title, max_value)
}

pub fn probe(config: &WeChatDesktopConfig) -> MacProbeReport {
    let ui = MacDesktopUi::new(config);
    let evaluated = ui.evaluate();
    let observation = evaluated.observation;
    let (roles, max_title_len, max_value_len) =
        evaluated
            .window
            .as_ref()
            .map_or((BTreeMap::new(), 0, 0), |window| {
                let mut roles = BTreeMap::new();
                let (_, title, value) = count_roles(window, &mut roles);
                (roles, title, value)
            });
    let message_lengths: Vec<_> = observation.active.as_ref().map_or_else(Vec::new, |active| {
        active.messages.iter().map(SecretBytes::len).collect()
    });
    let message_count = message_lengths.len();
    MacProbeReport {
        state: observation.state,
        reason: observation.reason,
        locked: evaluated.locked,
        trusted: evaluated.trusted,
        app_running: evaluated.pid.is_some(),
        pid: evaluated.pid,
        process_selection: format!(
            "principal_executable:{}",
            main_process_command(config.app_path()).unwrap_or("unknown")
        ),
        app_version: observation.app_version.clone(),
        traversal: observation.traversal,
        node_count: observation.node_count,
        roles,
        max_title_len,
        max_value_len,
        visible_row_count: observation.visible_row_count,
        conversation_count: observation.conversations.len(),
        identity_count: observation
            .conversations
            .iter()
            .filter(|target| target.identity.is_some())
            .count(),
        selected_count: usize::from(observation.active.is_some()),
        active_label_len: observation
            .active
            .as_ref()
            .map_or(0, |active| active.label.len()),
        message_len_min: message_lengths.iter().min().copied(),
        message_len_max: message_lengths.iter().max().copied(),
        message_count,
        composer_status: observation.composer_status,
        draft_len: observation
            .active
            .as_ref()
            .map_or(0, |active| active.draft.len()),
        send_controls: observation.send_control_count,
        readiness: evaluate_readiness(AxReadinessInput {
            state_ready: observation.state == DesktopConnectorState::Ready,
            locked: observation.locked,
            trusted: observation.trusted,
            app_running: observation.app_running,
            app_version: observation.app_version.as_deref(),
            supported_version_prefix: &ui.supported_version_prefix,
            traversal: observation.traversal,
            node_count: observation.node_count,
            visible_row_count: observation.visible_row_count,
            conversation_count: observation.conversations.len(),
            identity_count: observation
                .conversations
                .iter()
                .filter(|target| target.identity.is_some())
                .count(),
            selected_count: usize::from(observation.active.is_some()),
            composer_status: observation.composer_status,
            send_controls: usize::from(
                observation
                    .active
                    .as_ref()
                    .is_some_and(|active| active.send_control_available),
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            origin: CgPoint { x, y },
            size: CgSize { width, height },
        }
    }

    fn row(label: Option<&str>, identity: Option<&str>) -> Node {
        Node {
            role: "AXRow".into(),
            title: label.map(str::to_owned),
            identifier: identity.map(str::to_owned),
            frame: Some(frame(10.0, 10.0, 100.0, 40.0)),
            ..Node::default()
        }
    }

    fn input(value: Option<&str>) -> Node {
        Node {
            role: "AXTextArea".into(),
            value: value.map(str::to_owned),
            frame: Some(frame(500.0, 300.0, 200.0, 60.0)),
            ..Node::default()
        }
    }

    fn send_button() -> Node {
        Node {
            role: "AXButton".into(),
            title: Some("Send".into()),
            enabled: true,
            frame: Some(frame(700.0, 300.0, 80.0, 40.0)),
            ..Node::default()
        }
    }

    fn ready_tree() -> Node {
        window(vec![selected_row(), input(Some("")), send_button()])
    }

    fn selected_row() -> Node {
        let mut selected = row(Some("conversation"), Some("identity"));
        selected.selected = true;
        selected
    }

    fn structural_readiness(
        observation: &UiObservation,
        traversal: AxTraversalStatus,
    ) -> AxReadiness {
        evaluate_readiness(AxReadinessInput {
            state_ready: observation.state == DesktopConnectorState::Ready,
            locked: observation.locked,
            trusted: observation.trusted,
            app_running: observation.app_running,
            app_version: observation.app_version.as_deref().or(Some("4.2.1")),
            supported_version_prefix: "4.2.1",
            traversal,
            node_count: observation.node_count,
            visible_row_count: observation.visible_row_count,
            conversation_count: observation.conversations.len(),
            identity_count: observation
                .conversations
                .iter()
                .filter(|target| target.identity.is_some())
                .count(),
            selected_count: usize::from(observation.active.is_some()),
            composer_status: observation.composer_status,
            send_controls: usize::from(
                observation
                    .active
                    .as_ref()
                    .is_some_and(|active| active.send_control_available),
            ),
        })
    }

    #[derive(Default)]
    struct TestElement {
        node: Node,
        children: Vec<TestElement>,
        fail_children: bool,
    }

    impl TraversalElement for TestElement {
        type Node = Node;

        fn children(&mut self) -> Result<Vec<Self>, AXError> {
            if self.fail_children {
                Err(CHILD_ENUMERATION_FAILED)
            } else {
                Ok(std::mem::take(&mut self.children))
            }
        }

        fn into_node(self) -> Self::Node {
            self.node
        }

        fn empty_node() -> Self::Node {
            Node::default()
        }

        fn push_child(node: &mut Self::Node, child: Self::Node) {
            node.children.push(child);
        }
    }

    fn nested_element(levels: usize) -> TestElement {
        let mut element = TestElement::default();
        for _ in 0..levels {
            element = TestElement {
                node: Node::default(),
                children: vec![element],
                fail_children: false,
            };
        }
        element
    }

    #[test]
    fn zero_length_cf_string_is_positive_empty_evidence() {
        let empty = CfString::new("").expect("CoreFoundation must create an empty CFString");
        let value = cf_string(empty.as_ref()).expect("an empty CFString must remain readable");
        assert!(value.is_empty());
        let node = input(Some(&value));
        assert_eq!(
            composer_status(std::slice::from_ref(&&node), Some(&node)),
            ComposerStatus::Empty
        );
    }

    #[test]
    fn nul_containing_cfstrings_are_never_empty_or_positive_send_evidence() {
        for units in [
            vec![0_u16],
            vec![
                0,
                b'd' as u16,
                b'r' as u16,
                b'a' as u16,
                b'f' as u16,
                b't' as u16,
            ],
            vec![
                b'd' as u16,
                b'r' as u16,
                b'a' as u16,
                b'f' as u16,
                b't' as u16,
                0,
            ],
            vec![0, b'd' as u16, 0, b'r' as u16, 0],
        ] {
            let value = CfString::from_utf16(&units).expect("CoreFoundation must preserve NUL");
            let value =
                cf_string(value.as_ref()).expect("NUL-containing CFString must be readable");
            assert!(
                !value.is_empty(),
                "NUL must not truncate the value to empty"
            );
            let node = input(Some(&value));
            let status = composer_status(std::slice::from_ref(&&node), Some(&node));
            assert_eq!(status, ComposerStatus::NonEmpty);
            assert!(
                !draft_is_replaceable(&value, b"replacement"),
                "a NUL-containing draft must not authorize overwrite"
            );
            assert!(
                !positively_empty_after_send(status, value.len()),
                "a NUL-containing draft must not authorize false post-send success"
            );
        }
    }

    #[test]
    fn unpaired_surrogate_cfstring_remains_unreadable() {
        let value = CfString::from_utf16(&[0xd800]).expect("CoreFoundation must create the string");
        assert_eq!(cf_string(value.as_ref()), None);
    }

    #[test]
    fn null_and_non_cfstring_values_remain_unreadable() {
        assert_eq!(cf_string(ptr::null()), None);

        let url =
            unsafe { CFURLCreateFromFileSystemRepresentation(ptr::null(), b"/".as_ptr(), 1, 1) };
        let url = CfOwned::owned(url).expect("CoreFoundation must create a file URL");
        assert_eq!(cf_string(url.as_ref()), None);
    }

    #[test]
    fn draft_writes_require_positive_readable_composer_evidence() {
        for (status, expected_reason) in [
            (
                ComposerStatus::Absent,
                DesktopReasonCode::NoActiveConversation,
            ),
            (ComposerStatus::Unreadable, DesktopReasonCode::DraftMismatch),
            (
                ComposerStatus::Ambiguous,
                DesktopReasonCode::UiStructureUnrecognized,
            ),
        ] {
            let mut writes = 0_usize;
            let result = with_readable_composer(status, || {
                writes += 1;
                Ok::<(), DesktopFailure>(())
            });
            assert_eq!(result.unwrap_err().reason, expected_reason);
            assert_eq!(writes, 0, "{status:?} must prevent every draft write");
        }

        for status in [ComposerStatus::Empty, ComposerStatus::NonEmpty] {
            let mut writes = 0_usize;
            with_readable_composer(status, || {
                writes += 1;
                Ok::<(), DesktopFailure>(())
            })
            .unwrap();
            assert_eq!(writes, 1, "{status:?} must retain the draft-write path");
        }
    }

    fn window(children: Vec<Node>) -> Node {
        Node {
            role: "AXWindow".into(),
            frame: Some(frame(0.0, 0.0, 1000.0, 600.0)),
            children,
            ..Node::default()
        }
    }

    #[test]
    fn analysis_counts_textless_visible_rows_before_filtering() {
        let observation = analyze(&window(vec![
            row(Some("first"), Some("identity-1")),
            row(None, Some("identity-2")),
        ]))
        .unwrap();
        assert_eq!(observation.visible_row_count, 2);
        assert_eq!(observation.conversations.len(), 1);
        assert!(
            !evaluate_readiness(AxReadinessInput {
                state_ready: true,
                locked: false,
                trusted: true,
                app_running: true,
                app_version: Some("4.2.1"),
                supported_version_prefix: "4.2.1",
                traversal: AxTraversalStatus::Complete,
                node_count: 3,
                visible_row_count: observation.visible_row_count,
                conversation_count: observation.conversations.len(),
                identity_count: observation
                    .conversations
                    .iter()
                    .filter(|target| target.identity.is_some())
                    .count(),
                selected_count: usize::from(observation.active.is_some()),
                composer_status: observation.composer_status,
                send_controls: 0,
            })
            .send_structure_ready
        );
    }

    #[test]
    fn analysis_reports_the_collected_send_control_count() {
        let single = analyze(&ready_tree()).unwrap();
        assert_eq!(single.send_control_count, 1);
        assert!(
            single
                .active
                .as_ref()
                .expect("an active conversation")
                .send_control_available
        );
        assert!(
            structural_readiness(&single, AxTraversalStatus::Complete).send_structure_ready,
            "exactly one send control keeps the tree ready"
        );

        let none = analyze(&window(vec![selected_row(), input(Some(""))])).unwrap();
        assert_eq!(none.send_control_count, 0);
        assert!(
            !none
                .active
                .as_ref()
                .expect("an active conversation")
                .send_control_available
        );
        assert!(
            !structural_readiness(&none, AxTraversalStatus::Complete).send_structure_ready,
            "no send control must block the send-structure gate"
        );

        let doubled = analyze(&window(vec![
            selected_row(),
            input(Some("")),
            send_button(),
            send_button(),
        ]))
        .unwrap();
        assert_eq!(doubled.send_control_count, 2);
        assert!(
            !doubled
                .active
                .as_ref()
                .expect("an active conversation")
                .send_control_available
        );
        assert!(
            !structural_readiness(&doubled, AxTraversalStatus::Complete).send_structure_ready,
            "an ambiguous send control must block the send-structure gate"
        );
    }

    #[test]
    fn depth_exhaustion_fails_structural_readiness_closed() {
        let mut remaining = MAX_NODES;
        let (_, traversal) = build_tree(nested_element(MAX_DEPTH + 2), 0, &mut remaining);
        assert_eq!(traversal, AxTraversalStatus::DepthExhausted);
        let observation = analyze(&ready_tree()).unwrap();
        assert!(!structural_readiness(&observation, traversal).send_structure_ready);
    }

    #[test]
    fn node_budget_exhaustion_fails_structural_readiness_closed() {
        let root = TestElement {
            node: Node::default(),
            children: vec![TestElement::default()],
            fail_children: false,
        };
        let mut remaining = 1;
        let (_, traversal) = build_tree(root, 0, &mut remaining);
        assert_eq!(traversal, AxTraversalStatus::NodeBudgetExhausted);
        let observation = analyze(&ready_tree()).unwrap();
        assert!(!structural_readiness(&observation, traversal).send_structure_ready);
    }

    #[test]
    fn child_enumeration_failure_after_ready_partial_tree_fails_closed() {
        let root = TestElement {
            node: ready_tree(),
            children: Vec::new(),
            fail_children: true,
        };
        let mut remaining = MAX_NODES;
        let (window, traversal) = build_tree(root, 0, &mut remaining);
        assert_eq!(traversal, AxTraversalStatus::ChildEnumerationFailed);
        let observation = analyze(&window).unwrap();
        assert_eq!(observation.state, DesktopConnectorState::Ready);
        assert!(
            !structural_readiness(&observation, traversal).send_structure_ready,
            "an otherwise-ready partial tree must not pass after child enumeration fails"
        );
    }

    #[test]
    fn frameless_non_sidebar_row_is_ambiguous_and_fails_closed() {
        let valid_sidebar_row = row(Some("sidebar"), Some("sidebar-identity"));
        let mut frameless = row(Some("not-sidebar"), Some("identity"));
        frameless.frame = None;
        frameless.selected = true;
        let tree = window(vec![
            valid_sidebar_row,
            frameless,
            input(Some("")),
            send_button(),
        ]);
        let failure = analyze(&tree).expect_err(
            "a valid sidebar row must not hide an adjacent frameless row with unknown geometry",
        );
        assert_eq!(failure.reason, DesktopReasonCode::UiStructureUnrecognized);
    }

    #[test]
    fn frameless_row_with_known_sidebar_ancestry_is_accepted() {
        let mut frameless = row(Some("sidebar"), Some("identity"));
        frameless.frame = None;
        frameless.selected = true;
        let sidebar = Node {
            role: "AXGroup".into(),
            frame: Some(frame(0.0, 0.0, 300.0, 500.0)),
            children: vec![frameless],
            ..Node::default()
        };
        let observation = analyze(&window(vec![sidebar, input(Some("")), send_button()])).unwrap();
        assert_eq!(observation.visible_row_count, 1);
        assert!(observation.active.is_some());
    }

    #[test]
    fn composer_observation_does_not_invent_empty_text() {
        let unreadable = input(None);
        assert_eq!(composer_status(&[], None), ComposerStatus::Absent);
        assert_eq!(
            composer_status(std::slice::from_ref(&&unreadable), Some(&unreadable)),
            ComposerStatus::Unreadable
        );
        let empty = input(Some(""));
        assert_eq!(
            composer_status(std::slice::from_ref(&&empty), Some(&empty)),
            ComposerStatus::Empty
        );
        let non_empty = input(Some("draft"));
        assert_eq!(
            composer_status(std::slice::from_ref(&&non_empty), Some(&non_empty)),
            ComposerStatus::NonEmpty
        );
        assert_eq!(
            composer_status(&[&empty, &non_empty], Some(&empty)),
            ComposerStatus::Ambiguous
        );
    }
}
