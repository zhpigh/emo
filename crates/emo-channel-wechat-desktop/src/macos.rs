//! Detection-only Accessibility access to the installed WeChat app.
//! The live path inspects structure, never chat values or identifiers. It
//! has no Accessibility write or action bindings.

#[cfg(test)]
use std::collections::BTreeMap;
use std::ffi::{CString, c_char, c_double, c_int, c_long, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use emo_core::{DesktopConnectorState, DesktopFailure, DesktopReasonCode, SecretBytes};

use crate::config::WeChatDesktopConfig;
use crate::host::{
    HostProbes, HostProcessCandidate, SelectedHost, WeChatBundle, resolve_client_bundle,
    select_host_process,
};
use crate::model::{DesktopUi, UiObservation};
#[cfg(test)]
use crate::model::{VisibleConversation, VisibleTarget, sanitize_ui_text, target_id_for};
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

#[cfg(test)]
fn no_active_conversation() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::NoActiveConversation,
    )
}

#[cfg(test)]
fn draft_mismatch() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::DraftMismatch,
    )
}

/// Gate every draft write on positive, readable composer evidence from the
/// same observation. The closure is never invoked for absent, unreadable, or
/// ambiguous evidence, and the returned failures contain metadata only.
#[cfg(test)]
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
#[cfg(test)]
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
    role: String,
    #[cfg(test)]
    title: Option<String>,
    #[cfg(test)]
    value: Option<String>,
    #[cfg(test)]
    description: Option<String>,
    #[cfg(test)]
    identifier: Option<String>,
    frame: Option<Rect>,
    #[cfg(test)]
    selected: bool,
    #[cfg(test)]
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
    Node {
        role: ax_string(element.as_ref(), "AXRole").unwrap_or_default(),
        frame: ax_frame(element.as_ref()),
        children: Vec::new(),
        #[cfg(test)]
        title: None,
        #[cfg(test)]
        value: None,
        #[cfg(test)]
        description: None,
        #[cfg(test)]
        identifier: None,
        #[cfg(test)]
        selected: false,
        #[cfg(test)]
        enabled: false,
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

/// Bundle identifier of the bundle that owns an executable, if it can be read.
///
/// This reads only the bundle identifier, never any UI content.
fn bundle_identifier(executable: &Path) -> Option<String> {
    // Walk up from the executable to the nearest `.app` bundle.
    let mut current = executable.parent();
    while let Some(directory) = current {
        if directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".app"))
        {
            return bundle_info_string(directory, "CFBundleIdentifier");
        }
        current = directory.parent();
    }
    None
}

fn bundle_info_string(bundle_path: &Path, key: &str) -> Option<String> {
    let c_string = CString::new(bundle_path.as_os_str().as_bytes()).ok()?;
    let url = CfOwned::owned(unsafe {
        CFURLCreateFromFileSystemRepresentation(
            ptr::null(),
            c_string.as_ptr().cast::<u8>(),
            c_string.as_bytes().len() as c_long,
            0,
        )
    })?;
    let bundle = CfOwned::owned(unsafe { CFBundleCreate(ptr::null(), url.as_ref()) })?;
    let key = CfString::new(key)?;
    let value = unsafe { CFBundleGetValueForInfoDictionaryKey(bundle.as_ref(), key.as_ref()) };
    cf_string(value)
}

/// Collect the running WeChat-family processes that belong to the configured
/// client bundle.
///
/// The main executable, the nested `WeChatAppEx` interface bundle, and every
/// helper are all reported; the decision about which one owns the
/// accessibility tree is made by [`select_host_process`].
fn wechat_family_candidates(bundle: &WeChatBundle) -> Vec<HostProcessCandidate> {
    let count = unsafe { proc_listallpids(ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0_i32; count as usize * 2];
    let used = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as c_int) };
    let mut candidates = Vec::new();
    for pid in pids.into_iter().take(used.max(0) as usize) {
        if pid <= 0 {
            continue;
        }
        let Some(path) = pid_path(pid) else {
            continue;
        };
        if !path.starts_with(&bundle.root) {
            continue;
        }
        let bundle_id = bundle_identifier(&path);
        candidates.push(HostProcessCandidate {
            pid,
            executable: path,
            bundle_id,
        });
    }
    candidates
}

/// Whether a process exposes at least one live accessibility window.
///
/// This is the evidence the host selection is based on. Which process of the
/// client owns the window was measured differently on the same machine in
/// different observations, so the choice cannot be made from the bundle name.
fn exposes_accessibility_window(pid: c_int) -> bool {
    let Some(application) = CfOwned::owned(unsafe { AXUIElementCreateApplication(pid) }) else {
        return false;
    };
    let Ok(windows) = ax_array(application.as_ref(), "AXWindows") else {
        return false;
    };
    windows.iter().any(|window| {
        ax_string(window.as_ref(), "AXRole").as_deref() == Some("AXWindow")
            && !ax_boolean(window.as_ref(), "AXMinimized").unwrap_or(false)
    })
}

/// Collect the observations for every candidate process.
fn probe_candidates(candidates: &[HostProcessCandidate]) -> HostProbes {
    let mut probes = HostProbes::new();
    for candidate in candidates {
        probes.insert(
            candidate.pid,
            crate::host::HostProbe {
                exposes_window: exposes_accessibility_window(candidate.pid),
            },
        );
    }
    probes
}

/// Resolve the accessibility host for a client bundle.
///
/// The WeChat 4.x client is not one process: `WeChat.app` ships a main
/// executable, a nested `WeChatAppEx.app` interface bundle, and several
/// helpers. Selecting "the principal executable" therefore never reaches a
/// tree, and neither does selecting a helper. The host is the eligible
/// process that actually exposes an accessibility window.
fn resolve_host(bundle: &WeChatBundle) -> Option<SelectedHost> {
    let candidates = wechat_family_candidates(bundle);
    let probes = probe_candidates(&candidates);
    // No eligible process, or an ambiguous choice, is reported as "no
    // client" rather than guessed.
    select_host_process(bundle, &candidates, &probes).ok()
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
#[cfg(test)]
fn first_identity(node: &Node) -> Option<String> {
    // Only the row's own identifier is trusted. Child identifiers are often
    // shared role names and would make lookalike rows collide again.
    node.identifier
        .as_deref()
        .and_then(|value| sanitize_ui_text(value, 256))
}

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
fn input_area(node: &Node) -> f64 {
    node.frame
        .map_or(0.0, |frame| frame.size.width * frame.size.height)
}

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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
    pid: Option<c_int>,
    /// Metadata-only description of how the accessibility host was selected.
    selection: Option<String>,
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
                pid: None,
                selection: None,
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
                pid: None,
                selection: None,
            };
        }
        let Some(bundle) = resolve_client_bundle(&self.app_path) else {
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
                pid: None,
                selection: None,
            };
        };
        let Some(host) = resolve_host(&bundle) else {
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
                pid: None,
                selection: None,
            };
        };
        let pid = host.pid;
        // The version always describes the client bundle the owner is
        // running. Reading the nested interface bundle's version would report
        // the helper framework release and wrongly fail the version gate.
        let version = bundle_version(bundle.client_version_bundle());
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
                pid: Some(pid),
                selection: Some(host.selection.clone()),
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
                pid: Some(pid),
                selection: Some(host.selection.clone()),
            };
        }

        let observation = match CfOwned::owned(unsafe { AXUIElementCreateApplication(pid) })
            .ok_or_else(tree_unavailable)
            .and_then(|application| Self::active_window(application.as_ref()))
        {
            Ok(element) => {
                let mut remaining = MAX_NODES;
                let (window, traversal) = build_node(element, 0, &mut remaining);
                detect_structure(&window, traversal, version)
            }
            Err(failure) => UiObservation::blocked_with_context(
                failure.state,
                failure.reason,
                Some(version),
                false,
                true,
                true,
                0,
                AxTraversalStatus::NotAttempted,
            ),
        };
        Evaluated {
            observation,
            pid: Some(pid),
            selection: Some(host.selection),
        }
    }
}

/// Report structural evidence, but never promote a native observation to
/// Ready. A matched version prefix permits detection only.
fn detect_structure(window: &Node, traversal: AxTraversalStatus, version: String) -> UiObservation {
    let rows = (|| {
        if traversal != AxTraversalStatus::Complete {
            return Err(tree_unavailable());
        }
        let frame = window.frame.ok_or_else(ui_structure_unrecognized)?;
        if frame.size.width < 100.0 || frame.size.height < 100.0 {
            return Err(ui_structure_unrecognized());
        }
        let split_x = frame.origin.x + (frame.size.width * 0.42).min(360.0);
        let mut rows = Vec::new();
        collect_rows(window, split_x, false, &mut rows)?;
        if rows.is_empty() {
            return Err(tree_unavailable());
        }
        Ok(rows.len())
    })();
    let reason = match &rows {
        Ok(_) => DesktopReasonCode::DesktopOperationsPaused,
        Err(failure) => failure.reason,
    };
    let mut observation = UiObservation::blocked_with_context(
        DesktopConnectorState::Error,
        reason,
        Some(version),
        false,
        true,
        true,
        count_nodes(window),
        traversal,
    );
    observation.visible_row_count = rows.unwrap_or(0);
    observation
}

impl DesktopUi for MacDesktopUi {
    fn observe(&self) -> UiObservation {
        self.evaluate().observation
    }

    fn polls_for_messages(&self) -> bool {
        false
    }

    fn set_draft(&self, _target_id: &str, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(self.observe().failure())
    }

    fn click_send(&self, _target_id: &str, _expected: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(self.observe().failure())
    }

    fn clear_draft(&self, _target_id: &str) -> Result<(), DesktopFailure> {
        Err(self.observe().failure())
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
    /// PID of the process selected for AX access. Depending on which
    /// selection rule fired, this is the main client process or the
    /// interface host `WeChatAppEx`. It is never a helper PID: helpers
    /// expose no accessibility UI.
    pub pid: Option<i32>,
    /// Metadata-only description of how the host process was selected. It
    /// names the process kind and pid, never any UI content.
    pub process_selection: String,
    pub app_version: Option<String>,
    pub traversal: AxTraversalStatus,
    pub node_count: usize,
    pub visible_row_count: usize,
    /// Metadata-only structural diagnostics; not host isolation evidence.
    pub readiness: AxReadiness,
}

pub fn probe(config: &WeChatDesktopConfig) -> MacProbeReport {
    let ui = MacDesktopUi::new(config);
    let evaluated = ui.evaluate();
    let observation = evaluated.observation;
    let readiness = evaluate_readiness(AxReadinessInput {
        state_ready: false,
        locked: observation.locked,
        trusted: observation.trusted,
        app_running: observation.app_running,
        app_version: observation.app_version.as_deref(),
        supported_version_prefix: &ui.supported_version_prefix,
        traversal: observation.traversal,
        node_count: observation.node_count,
        visible_row_count: observation.visible_row_count,
        conversation_count: 0,
        identity_count: 0,
        selected_count: 0,
        composer_status: ComposerStatus::Absent,
        send_controls: 0,
    });
    MacProbeReport {
        state: observation.state,
        reason: observation.reason,
        locked: observation.locked,
        trusted: observation.trusted,
        app_running: observation.app_running,
        pid: evaluated.pid,
        process_selection: evaluated.selection.unwrap_or_else(|| {
            // No host was selected. Report the configured bundle rather than
            // guessing, and never imply that a helper was used.
            match resolve_client_bundle(config.app_path()) {
                Some(bundle) if bundle.is_interface_bundle => {
                    "interface_bundle_configured:no_ui_host".to_owned()
                }
                Some(_) => "client_bundle_configured:no_ui_host".to_owned(),
                None => "client_bundle_unresolved".to_owned(),
            }
        }),
        app_version: observation.app_version,
        traversal: observation.traversal,
        node_count: observation.node_count,
        visible_row_count: observation.visible_row_count,
        readiness,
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
    fn native_connector_does_not_poll_inbound() {
        use std::time::Duration;

        let config = WeChatDesktopConfig::new(
            "/fixture/WeChat.app",
            "4.2.1",
            Vec::new(),
            Duration::from_millis(250),
        )
        .unwrap();
        // Check the receive policy without connecting or observing the host.
        assert!(!MacDesktopUi::new(&config).polls_for_messages());
    }

    #[test]
    fn an_unresolvable_client_bundle_is_not_reported_as_running() {
        // A configured path that does not exist cannot own a process. The
        // connector must report `app_not_running` rather than guessing.
        let bundle = resolve_client_bundle(Path::new("/nonexistent/WeChat.app"));
        assert!(bundle.is_none());
        assert!(resolve_host(&WeChatBundle::new("/nonexistent/WeChat.app")).is_none());
    }

    #[test]
    fn a_bundle_with_no_ui_host_is_never_reported_as_running() {
        // The bundle resolves, but no process in it owns the accessibility
        // tree. The connector must fail closed instead of claiming a client
        // is running.
        let bundle = WeChatBundle::new("/nonexistent/WeChat.app");
        assert!(resolve_host(&bundle).is_none());
    }

    #[test]
    fn native_detection_distinguishes_missing_tree_from_policy_pause() {
        for (tree, traversal, reason, rows) in [
            (
                window(Vec::new()),
                AxTraversalStatus::Complete,
                DesktopReasonCode::AccessibilityTreeUnavailable,
                0,
            ),
            (
                ready_tree(),
                AxTraversalStatus::ChildEnumerationFailed,
                DesktopReasonCode::AccessibilityTreeUnavailable,
                0,
            ),
            (
                ready_tree(),
                AxTraversalStatus::Complete,
                DesktopReasonCode::DesktopOperationsPaused,
                1,
            ),
        ] {
            let observation = detect_structure(&tree, traversal, "4.2.1".into());
            assert_eq!(observation.state, DesktopConnectorState::Error);
            assert_eq!(observation.reason, reason);
            assert_eq!(observation.visible_row_count, rows);
            assert!(observation.conversations.is_empty());
            assert!(observation.active.is_none());
            let status = crate::model::status_from("wechat", &observation, true, "4.2.1", false);
            assert_eq!(status.capabilities, emo_core::DesktopCapabilities::none());
            let encoded = serde_json::to_string(&status).unwrap();
            assert_eq!(
                serde_json::from_str::<emo_core::DesktopStatus>(&encoded)
                    .unwrap()
                    .reason,
                reason
            );
            assert!(!encoded.contains("\"identity\""));
            assert!(!encoded.contains("\"conversation\""));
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
