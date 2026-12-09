//! Selection of the WeChat process that actually owns the accessibility UI.
//!
//! The installed WeChat 4.x client is not a single process. The bundle
//! `WeChat.app` ships a main executable, a nested `WeChatAppEx.app` bundle,
//! and several helpers. Which one owns the accessibility tree is **not** a
//! property of the bundle name: it was measured differently on the same
//! machine depending on the session state. The main executable answered with
//! a real `AXWindow` in one observation and with nothing at all in another;
//! the nested `WeChatAppEx` bundle answered with a menu bar only.
//!
//! So the selection is made from evidence, not from a name: every running
//! process in the client bundle is classified, helpers are excluded, and the
//! survivors are probed for an accessibility window. The process that actually
//! exposes one is the host.
//!
//! This module holds the pure decision logic so it can be exercised offline
//! with fixtures instead of a running WeChat. Nothing here reads a message, a
//! contact name, or any other UI text: it only compares executable paths,
//! bundle identifiers, and whether a window was observed.
//!
//! The version always comes from the client's own bundle (`WeChat.app`), never
//! from a nested helper bundle. Helper bundles carry their own framework
//! version, which does not describe the client the owner is running.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Bundle identifier shared by the nested helper applications on macOS. Both
/// the generic helper and the GPU helper ship under this identifier, so the
/// identifier alone cannot separate them from the UI process.
pub const HELPER_BUNDLE_ID: &str = "com.tencent.flue.helper";

/// Bundle identifier of the nested `WeChatAppEx` application bundle.
pub const APP_EX_BUNDLE_ID: &str = "com.tencent.flue.WeChatAppEx";

/// Bundle identifier of the top-level WeChat client bundle.
pub const WECHAT_BUNDLE_ID: &str = "com.tencent.xinWeChat";

/// The kind of WeChat-family process a candidate executable represents.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostProcessKind {
    /// The top-level `WeChat` executable inside `WeChat.app`.
    MainClient,
    /// The nested `WeChatAppEx` executable in the nested interface bundle.
    InterfaceHost,
    /// A crash reporter, GPU helper, network helper, or any other nested
    /// executable. These never own the conversation UI.
    Helper,
    /// An executable inside the client bundle whose role could not be
    /// determined. Treated exactly like a helper: an unknown process is never
    /// trusted with the accessibility tree.
    Unknown,
}

/// One candidate process, described by the facts a host can observe without
/// reading any UI.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HostProcessCandidate {
    pub pid: i32,
    /// Absolute path of the executable.
    pub executable: PathBuf,
    /// Bundle identifier of the bundle that owns the executable, when known.
    pub bundle_id: Option<String>,
}

impl HostProcessCandidate {
    pub fn new(pid: i32, executable: impl Into<PathBuf>) -> Self {
        Self {
            pid,
            executable: executable.into(),
            bundle_id: None,
        }
    }

    pub fn with_bundle_id(mut self, bundle_id: Option<&str>) -> Self {
        self.bundle_id = bundle_id.map(str::to_owned);
        self
    }
}

/// What was observed about one candidate process.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HostProbe {
    /// True when the process exposes at least one live accessibility window.
    pub exposes_window: bool,
}

/// The observations collected for the candidate processes, keyed by pid.
pub type HostProbes = BTreeMap<i32, HostProbe>;

/// The process the connector will use for accessibility access, together with
/// the reason it was chosen.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SelectedHost {
    pub pid: i32,
    pub kind: HostProcessKind,
    /// Stable, metadata-only description of the selection. It names the
    /// process kind and pid, never any UI content.
    pub selection: String,
}

/// Why no host could be selected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostSelectionError {
    /// No process in the client bundle can own the tree. The client is not
    /// running, or only helpers are running.
    NoEligibleProcess,
    /// More than one eligible process exposes an accessibility window. The
    /// owner must be asked which one to observe; guessing is not allowed.
    Ambiguous,
}

/// The client bundle the owner configured, e.g. `/Applications/WeChat.app`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WeChatBundle {
    /// Canonical path of the client bundle.
    pub root: PathBuf,
    /// `WeChat.app/Contents/MacOS` — the directory holding the main client
    /// executable and any sibling helper bundles.
    pub executable_root: PathBuf,
    /// True when the configured bundle is itself the nested interface bundle
    /// (`WeChatAppEx.app`) rather than the client bundle.
    pub is_interface_bundle: bool,
}

impl WeChatBundle {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let executable_root = root.join("Contents/MacOS");
        let is_interface_bundle = root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("WeChatAppEx.app"));
        Self {
            root,
            executable_root,
            is_interface_bundle,
        }
    }

    /// The bundle whose version describes the client the owner is running.
    ///
    /// This is always the configured client bundle. It is never the nested
    /// helper bundle, whose version describes the helper framework instead.
    pub fn client_version_bundle(&self) -> &Path {
        &self.root
    }
}

/// Resolve the client bundle that owns the installed client.
///
/// The owner may configure the nested interface bundle directly, for example
/// `/Applications/WeChat.app/Contents/MacOS/WeChatAppEx.app`. The version of
/// that bundle describes the nested framework (`2.5.9.26333` on a 4.2.1
/// client), not the client the owner is running. When the configured path is
/// nested inside a client bundle, the client bundle is used instead, so the
/// version always describes the client.
pub fn resolve_client_bundle(app_path: &Path) -> Option<WeChatBundle> {
    let canonical = app_path.canonicalize().ok()?;
    // The configured path may already be the client bundle.
    if is_client_bundle(&canonical) {
        return Some(WeChatBundle::new(canonical));
    }
    // The interface bundle lives two levels below the client bundle
    // (`WeChat.app/Contents/MacOS/WeChatAppEx.app`). Walk up to the enclosing
    // client bundle so the version describes the client, not the nested
    // framework.
    let mut current = canonical.parent();
    while let Some(directory) = current {
        if is_client_bundle(directory) {
            return Some(WeChatBundle::new(directory));
        }
        current = directory.parent();
    }
    Some(WeChatBundle::new(canonical))
}

/// Whether a path names the top-level WeChat client bundle.
fn is_client_bundle(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("WeChat.app"))
}

/// Classify one candidate executable relative to the configured client bundle.
///
/// A candidate is a helper when it lives inside a nested `.app` bundle, under
/// a framework `Helpers` tree, or outside the client bundle entirely. A
/// candidate is the interface host when it is the `WeChatAppEx` executable
/// inside the nested `WeChatAppEx.app` bundle.
pub fn classify(bundle: &WeChatBundle, candidate: &HostProcessCandidate) -> HostProcessKind {
    let executable = &candidate.executable;
    let Some(relative) = executable.strip_prefix(&bundle.root).ok() else {
        return HostProcessKind::Helper;
    };
    let components: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();

    // The configured bundle is itself the interface bundle.
    if bundle.is_interface_bundle {
        if executable.parent() == Some(bundle.executable_root.as_path())
            && executable
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("WeChatAppEx"))
        {
            return HostProcessKind::InterfaceHost;
        }
        return HostProcessKind::Helper;
    }

    // Anything inside a nested `.app` bundle is a separate application, and
    // anything under a framework `Helpers` tree is a Chromium-style helper.
    if components
        .iter()
        .any(|component| component.ends_with(".app") || component == "Helpers")
    {
        // `WeChatAppEx.app` is the one nested bundle that holds the interface
        // process. The helper executables inside it are named
        // `WeChatAppEx Helper` and `WeChatAppEx Helper (GPU)`, so the
        // executable name still decides.
        let is_interface_bundle = components
            .iter()
            .any(|component| component.eq_ignore_ascii_case("WeChatAppEx.app"));
        if is_interface_bundle {
            let executable_name = executable
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if executable_name.eq_ignore_ascii_case("WeChatAppEx") {
                return HostProcessKind::InterfaceHost;
            }
        }
        return HostProcessKind::Helper;
    }

    // Directly inside `Contents/MacOS` of the client bundle.
    if executable.parent() == Some(bundle.executable_root.as_path()) {
        let executable_name = executable
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if executable_name.eq_ignore_ascii_case("WeChat") {
            return HostProcessKind::MainClient;
        }
        // `WeChatHelper` and `XPlayer` ship as nested bundles, so a bare
        // executable here that is not the client is not the UI host and its
        // role is unknown.
        return HostProcessKind::Unknown;
    }

    // `Contents/Frameworks/crashpad_handler` and any other framework binary.
    HostProcessKind::Helper
}

/// Whether a candidate's bundle identifier proves it is a helper bundle.
pub fn helper_bundle_id(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| id.eq_ignore_ascii_case(HELPER_BUNDLE_ID))
}

/// Whether a candidate's bundle identifier proves it is the interface bundle.
pub fn interface_bundle_id(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| id.eq_ignore_ascii_case(APP_EX_BUNDLE_ID))
}

/// Whether a candidate is eligible to be observed at all.
///
/// Helpers and unknown processes are excluded. They expose no accessibility
/// UI, so observing one would report an empty tree as if the client simply
/// had no window.
pub fn is_eligible(bundle: &WeChatBundle, candidate: &HostProcessCandidate) -> bool {
    match classify(bundle, candidate) {
        HostProcessKind::Helper | HostProcessKind::Unknown => false,
        HostProcessKind::MainClient => true,
        HostProcessKind::InterfaceHost => {
            // The bundle identifier is the second, independent signal. A
            // helper bundle identifier disqualifies an otherwise
            // interface-shaped path, and a known identifier that is not the
            // interface bundle disqualifies it too. Only an unreadable
            // identifier is left to the path evidence.
            if helper_bundle_id(candidate.bundle_id.as_deref()) {
                return false;
            }
            if candidate.bundle_id.is_some() && !interface_bundle_id(candidate.bundle_id.as_deref())
            {
                return false;
            }
            true
        }
    }
}

/// Choose the process that owns the accessibility UI.
///
/// The choice is made from the observed evidence, not from the bundle name:
/// whichever eligible process actually exposes an accessibility window is the
/// host. That matters because the same client exposed its window from
/// different processes in different observations.
///
/// - Exactly one eligible process exposes a window: it is the host.
/// - More than one does: ambiguous, and the caller must fail closed.
/// - None does, but exactly one eligible process is running: it is used, and
///   the tree lookup then fails closed with `accessibility_tree_unavailable`.
/// - None does and several are running: ambiguous, and the caller must fail
///   closed.
pub fn select_host_process(
    bundle: &WeChatBundle,
    candidates: &[HostProcessCandidate],
    probes: &HostProbes,
) -> Result<SelectedHost, HostSelectionError> {
    let eligible: Vec<&HostProcessCandidate> = candidates
        .iter()
        .filter(|candidate| is_eligible(bundle, candidate))
        .collect();
    if eligible.is_empty() {
        return Err(HostSelectionError::NoEligibleProcess);
    }

    let with_window: Vec<&HostProcessCandidate> = eligible
        .iter()
        .copied()
        .filter(|candidate| {
            probes
                .get(&candidate.pid)
                .is_some_and(|probe| probe.exposes_window)
        })
        .collect();
    if with_window.len() > 1 {
        return Err(HostSelectionError::Ambiguous);
    }
    if let Some(candidate) = with_window.first() {
        return Ok(describe(bundle, candidate, "window_observed"));
    }
    if eligible.len() > 1 {
        // Several eligible processes are running and none exposes a window.
        // Which one to observe cannot be decided from evidence.
        return Err(HostSelectionError::Ambiguous);
    }
    let candidate = eligible[0];
    Ok(describe(bundle, candidate, "single_eligible_process"))
}

/// Describe a selected host in metadata-only terms.
fn describe(bundle: &WeChatBundle, candidate: &HostProcessCandidate, basis: &str) -> SelectedHost {
    let kind = classify(bundle, candidate);
    let label = match kind {
        HostProcessKind::MainClient => "main_client",
        HostProcessKind::InterfaceHost => "interface_host",
        HostProcessKind::Helper => "helper",
        HostProcessKind::Unknown => "unknown",
    };
    SelectedHost {
        pid: candidate.pid,
        kind,
        selection: format!("{label}:{basis}:{}", candidate.pid),
    }
}

/// Compare a client version against the configured supported prefix.
///
/// The version is the client's own bundle version. A helper bundle version
/// describes the nested framework, not the client, so it must never be used
/// here.
pub fn version_supported(version: &str, supported_version_prefix: &str) -> bool {
    version.starts_with(supported_version_prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT_ROOT: &str = "/Applications/WeChat.app";

    fn bundle() -> WeChatBundle {
        WeChatBundle::new(CLIENT_ROOT)
    }

    fn main_client() -> HostProcessCandidate {
        HostProcessCandidate::new(85993, format!("{CLIENT_ROOT}/Contents/MacOS/WeChat"))
            .with_bundle_id(Some(WECHAT_BUNDLE_ID))
    }

    fn interface_host() -> HostProcessCandidate {
        HostProcessCandidate::new(
            86139,
            format!("{CLIENT_ROOT}/Contents/MacOS/WeChatAppEx.app/Contents/MacOS/WeChatAppEx"),
        )
        .with_bundle_id(Some(APP_EX_BUNDLE_ID))
    }

    fn helper(pid: i32, name: &str) -> HostProcessCandidate {
        HostProcessCandidate::new(
            pid,
            format!(
                "{CLIENT_ROOT}/Contents/MacOS/WeChatAppEx.app/Contents/Frameworks/\
                 WeChatAppEx Framework.framework/Versions/C/Helpers/{name}.app/\
                 Contents/MacOS/{name}"
            ),
        )
        .with_bundle_id(Some(HELPER_BUNDLE_ID))
    }

    fn crashpad() -> HostProcessCandidate {
        HostProcessCandidate::new(
            85997,
            format!("{CLIENT_ROOT}/Contents/Frameworks/crashpad_handler"),
        )
        .with_bundle_id(Some(WECHAT_BUNDLE_ID))
    }

    /// Probes where only the listed pids expose an accessibility window.
    fn probes_exposing(pids: &[i32]) -> HostProbes {
        pids.iter()
            .map(|pid| {
                (
                    *pid,
                    HostProbe {
                        exposes_window: true,
                    },
                )
            })
            .collect()
    }

    fn no_probes() -> HostProbes {
        BTreeMap::new()
    }

    #[test]
    fn the_process_that_exposes_a_window_is_the_host() {
        // This is the observed 4.2.1 layout: the main executable exposed a
        // real `AXWindow` while the nested interface bundle exposed only a
        // menu bar. The selection follows the evidence, not the bundle name.
        let candidates = vec![
            main_client(),
            crashpad(),
            interface_host(),
            helper(86178, "WeChatAppEx Helper"),
            helper(86179, "WeChatAppEx Helper (GPU)"),
        ];
        let probes = probes_exposing(&[85993]);
        let selected =
            select_host_process(&bundle(), &candidates, &probes).expect("a host must be selected");
        assert_eq!(selected.pid, 85993);
        assert_eq!(selected.kind, HostProcessKind::MainClient);
        assert_eq!(selected.selection, "main_client:window_observed:85993");
    }

    #[test]
    fn the_interface_host_is_used_when_it_is_the_only_one_exposing_a_window() {
        // The same layout observed in the other direction: the nested bundle
        // exposed the window and the main executable exposed nothing.
        let candidates = vec![main_client(), interface_host()];
        let probes = probes_exposing(&[86139]);
        let selected =
            select_host_process(&bundle(), &candidates, &probes).expect("a host must be selected");
        assert_eq!(selected.pid, 86139);
        assert_eq!(selected.kind, HostProcessKind::InterfaceHost);
        assert_eq!(selected.selection, "interface_host:window_observed:86139");
    }

    #[test]
    fn a_helper_never_becomes_the_host_even_when_it_exposes_a_window() {
        // A helper exposes no accessibility UI. Selecting one would report an
        // empty tree as if the client had no window.
        for candidate in [
            crashpad(),
            helper(86178, "WeChatAppEx Helper"),
            helper(86179, "WeChatAppEx Helper (GPU)"),
        ] {
            assert_eq!(
                classify(&bundle(), &candidate),
                HostProcessKind::Helper,
                "{candidate:?} must be classified as a helper"
            );
            assert!(!is_eligible(&bundle(), &candidate));
        }
        let candidates = vec![
            main_client(),
            crashpad(),
            helper(86178, "WeChatAppEx Helper"),
            helper(86179, "WeChatAppEx Helper (GPU)"),
        ];
        // Even with a probe claiming the helper exposes a window, the helper
        // is not eligible and the main client stays the only candidate.
        let probes = probes_exposing(&[86178]);
        let selected =
            select_host_process(&bundle(), &candidates, &probes).expect("a host must be selected");
        assert_eq!(selected.pid, 85993);
        assert_eq!(selected.kind, HostProcessKind::MainClient);
    }

    #[test]
    fn helpers_alone_mean_no_client_is_running() {
        let candidates = vec![
            crashpad(),
            helper(86178, "WeChatAppEx Helper"),
            helper(86179, "WeChatAppEx Helper (GPU)"),
        ];
        assert_eq!(
            select_host_process(&bundle(), &candidates, &probes_exposing(&[86178])),
            Err(HostSelectionError::NoEligibleProcess)
        );
    }

    #[test]
    fn a_helper_bundle_id_disqualifies_an_interface_shaped_path() {
        // Defense in depth: even if a helper ever took the interface path,
        // its bundle identifier proves it is a helper.
        let disguised = HostProcessCandidate::new(
            86139,
            format!("{CLIENT_ROOT}/Contents/MacOS/WeChatAppEx.app/Contents/MacOS/WeChatAppEx"),
        )
        .with_bundle_id(Some(HELPER_BUNDLE_ID));
        assert!(!is_eligible(&bundle(), &disguised));
    }

    #[test]
    fn a_foreign_bundle_id_disqualifies_an_interface_shaped_path() {
        // A known identifier that is not the interface bundle is equally
        // disqualifying, whichever direction the mismatch goes.
        let foreign = HostProcessCandidate::new(
            86139,
            format!("{CLIENT_ROOT}/Contents/MacOS/WeChatAppEx.app/Contents/MacOS/WeChatAppEx"),
        )
        .with_bundle_id(Some(WECHAT_BUNDLE_ID));
        assert!(!is_eligible(&bundle(), &foreign));
    }

    #[test]
    fn an_unreadable_bundle_id_falls_back_to_the_path_evidence() {
        // Not every executable sits in a readable `.app` bundle. When the
        // identifier cannot be read, the path evidence alone decides.
        let unreadable = HostProcessCandidate::new(
            86139,
            format!("{CLIENT_ROOT}/Contents/MacOS/WeChatAppEx.app/Contents/MacOS/WeChatAppEx"),
        );
        assert!(is_eligible(&bundle(), &unreadable));
    }

    #[test]
    fn two_processes_exposing_a_window_are_ambiguous() {
        // More than one candidate exposing a window is ambiguous. The
        // connector must not guess which one owns the conversation.
        let candidates = vec![main_client(), interface_host()];
        let probes = probes_exposing(&[85993, 86139]);
        assert_eq!(
            select_host_process(&bundle(), &candidates, &probes),
            Err(HostSelectionError::Ambiguous)
        );
    }

    #[test]
    fn several_eligible_processes_without_a_window_are_ambiguous() {
        // Nothing exposes a window and the choice cannot be made from
        // evidence, so the connector fails closed rather than picking one.
        let candidates = vec![main_client(), interface_host()];
        assert_eq!(
            select_host_process(&bundle(), &candidates, &no_probes()),
            Err(HostSelectionError::Ambiguous)
        );
    }

    #[test]
    fn a_single_eligible_process_without_a_window_is_still_used() {
        // Exactly one eligible process is running and it exposes no window.
        // It is used, and the tree lookup then fails closed with
        // `accessibility_tree_unavailable` rather than reporting no client.
        let candidates = vec![main_client(), crashpad()];
        let selected = select_host_process(&bundle(), &candidates, &no_probes())
            .expect("a host must be selected");
        assert_eq!(selected.pid, 85993);
        assert_eq!(selected.kind, HostProcessKind::MainClient);
        assert_eq!(
            selected.selection,
            "main_client:single_eligible_process:85993"
        );
    }

    #[test]
    fn a_process_outside_the_client_bundle_is_never_selected() {
        let foreign = HostProcessCandidate::new(463, "/System/Library/CoreServices/Finder.app");
        assert_eq!(classify(&bundle(), &foreign), HostProcessKind::Helper);
        assert!(!is_eligible(&bundle(), &foreign));
        assert_eq!(
            select_host_process(&bundle(), &[foreign], &probes_exposing(&[463])),
            Err(HostSelectionError::NoEligibleProcess)
        );
    }

    #[test]
    fn an_unknown_executable_in_the_client_bundle_is_never_selected() {
        // `WeChatHelper.app` and `XPlayer.app` ship next to the client
        // executable. A bare executable that is not the client has an
        // unknown role and must not be trusted.
        let unknown =
            HostProcessCandidate::new(86100, format!("{CLIENT_ROOT}/Contents/MacOS/WeChatHelper"));
        assert_eq!(classify(&bundle(), &unknown), HostProcessKind::Unknown);
        assert!(!is_eligible(&bundle(), &unknown));
        assert_eq!(
            select_host_process(&bundle(), &[unknown], &probes_exposing(&[86100])),
            Err(HostSelectionError::NoEligibleProcess)
        );
    }

    #[test]
    fn the_interface_bundle_can_be_configured_directly() {
        // The owner may point the connector at the nested interface bundle.
        // It still resolves to the interface host, and the client version
        // still comes from the enclosing client bundle.
        let nested = WeChatBundle::new(format!("{CLIENT_ROOT}/Contents/MacOS/WeChatAppEx.app"));
        assert!(nested.is_interface_bundle);
        let candidate = HostProcessCandidate::new(
            86139,
            format!("{CLIENT_ROOT}/Contents/MacOS/WeChatAppEx.app/Contents/MacOS/WeChatAppEx"),
        )
        .with_bundle_id(Some(APP_EX_BUNDLE_ID));
        let selected = select_host_process(&nested, &[candidate], &probes_exposing(&[86139]))
            .expect("a host must be selected");
        assert_eq!(selected.pid, 86139);
        assert_eq!(selected.kind, HostProcessKind::InterfaceHost);
    }

    #[test]
    fn the_version_comes_from_the_client_bundle_not_the_helper_bundle() {
        // A 4.2.1 client ships a 2.5.9.26333 helper framework. The helper
        // version must not be compared against the client's prefix.
        assert!(version_supported("4.2.1", "4.2.1"));
        assert!(!version_supported("2.5.9.26333", "4.2.1"));
        assert!(!version_supported("4.3.0", "4.2.1"));
    }

    #[test]
    fn the_real_client_layout_fixture_selects_the_process_that_exposes_a_window() {
        // The fixture records the real 4.2.1 process layout observed on the
        // owner's machine. It keeps the selection logic honest against the
        // actual paths rather than a simplified sketch.
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fixture {
            description: String,
            client_bundle: String,
            client_version: String,
            interface_bundle_version: String,
            supported_version_prefix: String,
            candidates: Vec<FixtureCandidate>,
            expected_selection: FixtureSelection,
        }

        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct FixtureCandidate {
            pid: i32,
            executable: String,
            bundle_id: Option<String>,
        }

        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct FixtureSelection {
            pid: i32,
            kind: String,
            selection: String,
            /// Pids that exposed an accessibility window in the observation.
            window_exposing_pids: Vec<i32>,
        }

        let fixture: Fixture = serde_json::from_str(include_str!(
            "../tests/fixtures/wechat-host-process-selection.json"
        ))
        .unwrap();

        let bundle = WeChatBundle::new(fixture.client_bundle.clone());
        assert!(
            !fixture.description.is_empty(),
            "the fixture must record what it represents"
        );
        let candidates: Vec<HostProcessCandidate> = fixture
            .candidates
            .iter()
            .map(|candidate| {
                HostProcessCandidate::new(candidate.pid, candidate.executable.clone())
                    .with_bundle_id(candidate.bundle_id.as_deref())
            })
            .collect();
        let probes = probes_exposing(&fixture.expected_selection.window_exposing_pids);
        let selected =
            select_host_process(&bundle, &candidates, &probes).expect("a host must be selected");
        assert_eq!(selected.pid, fixture.expected_selection.pid);
        assert_eq!(selected.selection, fixture.expected_selection.selection);
        assert_eq!(
            selected.kind,
            match fixture.expected_selection.kind.as_str() {
                "interface_host" => HostProcessKind::InterfaceHost,
                "main_client" => HostProcessKind::MainClient,
                other => panic!("unknown fixture kind {other}"),
            }
        );
        // The client's own version passes the gate; the helper framework
        // version does not.
        assert!(version_supported(
            &fixture.client_version,
            &fixture.supported_version_prefix
        ));
        assert!(!version_supported(
            &fixture.interface_bundle_version,
            &fixture.supported_version_prefix
        ));
    }
}
