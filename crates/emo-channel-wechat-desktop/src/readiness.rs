//! Metadata-only evaluation of AX structure readiness.
//!
//! This is an offline contract for the live probe, not evidence that a real
//! WeChat host is isolated, unlocked, or safe to use. It contains no AX strings.

use serde::{Deserialize, Serialize};

pub use emo_core::DesktopTreeTraversalStatus as AxTraversalStatus;

/// Maximum transitions retained by a single in-memory recovery cycle. The
/// tracker stores no history, only the current state and bounded counter.
pub const MAX_RECOVERY_TRANSITIONS: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryState {
    Unverified,
    Ready,
    Blocked,
    Recovering,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySignal {
    ObserveReady,
    ObserveBlocked,
    BeginRecovery,
    RecoverySucceeded,
    RecoveryFailed,
}

/// Metadata-only composer observation. Only `Empty` can satisfy readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposerStatus {
    Empty,
    NonEmpty,
    Absent,
    Unreadable,
    Ambiguous,
}

/// Fixed-size, metadata-only recovery diagnostic. Invalid transitions fail
/// closed and the cycle cannot grow an unbounded event history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryTracker {
    state: RecoveryState,
    transitions: u8,
}

impl RecoveryTracker {
    pub const fn new() -> Self {
        Self {
            state: RecoveryState::Unverified,
            transitions: 0,
        }
    }

    pub const fn state(self) -> RecoveryState {
        self.state
    }

    pub const fn transitions(self) -> u8 {
        self.transitions
    }

    /// Apply one explicit observation/action. Returns false for an invalid
    /// transition. A valid transition attempt after the fixed budget fails the
    /// tracker; invalid transitions never alter its state.
    pub fn advance(&mut self, signal: RecoverySignal) -> bool {
        let next = match (self.state, signal) {
            (RecoveryState::Unverified, RecoverySignal::ObserveReady) => RecoveryState::Ready,
            (RecoveryState::Unverified, RecoverySignal::ObserveBlocked) => RecoveryState::Blocked,
            (RecoveryState::Ready, RecoverySignal::ObserveReady) => RecoveryState::Ready,
            (RecoveryState::Ready, RecoverySignal::ObserveBlocked) => RecoveryState::Blocked,
            (RecoveryState::Blocked, RecoverySignal::ObserveBlocked) => RecoveryState::Blocked,
            (RecoveryState::Blocked, RecoverySignal::BeginRecovery) => RecoveryState::Recovering,
            (RecoveryState::Recovering, RecoverySignal::ObserveBlocked) => {
                RecoveryState::Recovering
            }
            (RecoveryState::Recovering, RecoverySignal::RecoverySucceeded) => RecoveryState::Ready,
            (RecoveryState::Recovering, RecoverySignal::RecoveryFailed) => RecoveryState::Failed,
            (RecoveryState::Failed, _) => return false,
            _ => return false,
        };
        if next == self.state {
            return true;
        }
        if self.transitions >= MAX_RECOVERY_TRANSITIONS {
            self.state = RecoveryState::Failed;
            return false;
        }
        self.transitions += 1;
        self.state = next;
        true
    }
}

impl Default for RecoveryTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStatus {
    Pass,
    Blocked,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gate {
    pub name: &'static str,
    pub status: GateStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AxReadiness {
    /// True only when the structural prerequisites for a send are observed.
    /// This does not authorize a send or prove host isolation.
    pub send_structure_ready: bool,
    pub gates: Vec<Gate>,
}

/// Metadata collected by the existing live AX probe. No labels, identifiers,
/// message content, or drafts are accepted by this interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxReadinessInput<'a> {
    pub state_ready: bool,
    pub locked: bool,
    pub trusted: bool,
    pub app_running: bool,
    pub app_version: Option<&'a str>,
    pub supported_version_prefix: &'a str,
    pub traversal: AxTraversalStatus,
    pub node_count: usize,
    pub visible_row_count: usize,
    pub conversation_count: usize,
    pub identity_count: usize,
    pub selected_count: usize,
    pub composer_status: ComposerStatus,
    pub send_controls: usize,
}

/// Validate the literal-only supported-version prefix shared by configuration
/// and the live probe. Surrounding whitespace is ignored; embedded whitespace,
/// controls, and glob/pattern metacharacters are rejected.
pub fn valid_supported_version_prefix(prefix: &str) -> bool {
    let normalized = prefix.trim();
    !normalized.is_empty()
        && normalized
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
}

/// A send is verified empty only by a positive empty composer observation and
/// a zero-length draft. An absent/unreadable/ambiguous observation never passes.
pub fn positively_empty_after_send(status: ComposerStatus, draft_len: usize) -> bool {
    status == ComposerStatus::Empty && draft_len == 0
}

pub fn evaluate(input: AxReadinessInput<'_>) -> AxReadiness {
    let version_supported = if valid_supported_version_prefix(input.supported_version_prefix) {
        input
            .app_version
            .map(|version| version.starts_with(input.supported_version_prefix.trim()))
    } else {
        None
    };
    let traversal_complete = match input.traversal {
        AxTraversalStatus::Complete if input.node_count > 0 => Some(true),
        AxTraversalStatus::Complete => Some(false),
        AxTraversalStatus::NotAttempted => None,
        AxTraversalStatus::DepthExhausted
        | AxTraversalStatus::NodeBudgetExhausted
        | AxTraversalStatus::ChildEnumerationFailed => Some(false),
    };
    let gates = vec![
        gate("session_unlocked", !input.locked),
        gate("accessibility_trusted", input.trusted),
        gate("client_running", input.app_running),
        gate_optional("client_version_supported", version_supported),
        gate_optional("ax_tree_complete", traversal_complete),
        gate("ax_tree_observed", input.node_count > 0),
        gate(
            "conversation_rows_observed",
            input.visible_row_count > 0 && input.conversation_count > 0,
        ),
        gate(
            "all_visible_rows_represented_and_have_identity",
            input.visible_row_count > 0
                && input.conversation_count == input.visible_row_count
                && input.identity_count == input.visible_row_count,
        ),
        gate("one_active_conversation", input.selected_count == 1),
        gate_optional(
            "composer_empty",
            match input.composer_status {
                ComposerStatus::Empty => Some(true),
                ComposerStatus::NonEmpty => Some(false),
                ComposerStatus::Absent | ComposerStatus::Unreadable | ComposerStatus::Ambiguous => {
                    None
                }
            },
        ),
        gate("one_send_control", input.send_controls == 1),
    ];
    let send_structure_ready =
        input.state_ready && gates.iter().all(|check| check.status == GateStatus::Pass);
    AxReadiness {
        send_structure_ready,
        gates,
    }
}

fn gate(name: &'static str, satisfied: bool) -> Gate {
    Gate {
        name,
        status: if satisfied {
            GateStatus::Pass
        } else {
            GateStatus::Blocked
        },
    }
}

fn gate_optional(name: &'static str, satisfied: Option<bool>) -> Gate {
    Gate {
        name,
        status: match satisfied {
            Some(true) => GateStatus::Pass,
            Some(false) => GateStatus::Blocked,
            None => GateStatus::Unverified,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_ready_input() -> AxReadinessInput<'static> {
        AxReadinessInput {
            state_ready: true,
            locked: false,
            trusted: true,
            app_running: true,
            app_version: Some("4.2.1.0"),
            supported_version_prefix: "4.2.1",
            traversal: AxTraversalStatus::Complete,
            node_count: 10,
            visible_row_count: 2,
            conversation_count: 2,
            identity_count: 2,
            selected_count: 1,
            composer_status: ComposerStatus::Empty,
            send_controls: 1,
        }
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fixture {
        state_ready: bool,
        locked: bool,
        trusted: bool,
        app_running: bool,
        app_version: Option<String>,
        supported_version_prefix: String,
        traversal: AxTraversalStatus,
        node_count: usize,
        visible_row_count: usize,
        conversation_count: usize,
        identity_count: usize,
        selected_count: usize,
        composer_status: ComposerStatus,
        send_controls: usize,
        expected_send_structure_ready: bool,
    }

    fn evaluate_fixture(fixture: Fixture) -> AxReadiness {
        evaluate(AxReadinessInput {
            state_ready: fixture.state_ready,
            locked: fixture.locked,
            trusted: fixture.trusted,
            app_running: fixture.app_running,
            app_version: fixture.app_version.as_deref(),
            supported_version_prefix: &fixture.supported_version_prefix,
            traversal: fixture.traversal,
            node_count: fixture.node_count,
            visible_row_count: fixture.visible_row_count,
            conversation_count: fixture.conversation_count,
            identity_count: fixture.identity_count,
            selected_count: fixture.selected_count,
            composer_status: fixture.composer_status,
            send_controls: fixture.send_controls,
        })
    }

    #[test]
    fn metadata_fixture_meets_only_the_structural_send_gates() {
        let fixture: Fixture = serde_json::from_str(include_str!(
            "../tests/fixtures/wechat-ax-ready-metadata.json"
        ))
        .unwrap();
        let expected = fixture.expected_send_structure_ready;
        assert_eq!(evaluate_fixture(fixture).send_structure_ready, expected);

        let blocked: Fixture = serde_json::from_str(include_str!(
            "../tests/fixtures/wechat-ax-blocked-metadata.json"
        ))
        .unwrap();
        let expected = blocked.expected_send_structure_ready;
        assert_eq!(evaluate_fixture(blocked).send_structure_ready, expected);
    }

    #[test]
    fn blank_or_pattern_version_prefix_is_rejected_and_fails_closed() {
        for prefix in [
            "",
            "   \t",
            "*",
            " * ",
            "4.*",
            "*4.2",
            "4.?",
            "4.[2]",
            "4.2|3",
            "4.2/3",
            "4.2\\3",
            "4.2 {3}",
            "4.2 beta",
            "4.2\0beta",
        ] {
            assert!(
                !valid_supported_version_prefix(prefix),
                "prefix {prefix:?} must be invalid"
            );
            let readiness = evaluate(AxReadinessInput {
                supported_version_prefix: prefix,
                ..fixture_ready_input()
            });
            assert!(!readiness.send_structure_ready);
            assert_eq!(
                readiness
                    .gates
                    .iter()
                    .find(|gate| gate.name == "client_version_supported")
                    .unwrap()
                    .status,
                GateStatus::Unverified,
                "prefix {prefix:?} must never produce a supported-version pass"
            );
        }
        for prefix in ["4.2.1", " 4.2.\t", "4.2-beta_1+meta"] {
            assert!(
                valid_supported_version_prefix(prefix),
                "prefix {prefix:?} must be valid"
            );
        }
    }

    #[test]
    fn incomplete_traversal_never_reports_structural_readiness() {
        let ready = fixture_ready_input();
        for (traversal, expected_gate) in [
            (AxTraversalStatus::NotAttempted, GateStatus::Unverified),
            (AxTraversalStatus::DepthExhausted, GateStatus::Blocked),
            (AxTraversalStatus::NodeBudgetExhausted, GateStatus::Blocked),
            (
                AxTraversalStatus::ChildEnumerationFailed,
                GateStatus::Blocked,
            ),
        ] {
            let readiness = evaluate(AxReadinessInput { traversal, ..ready });
            assert!(!readiness.send_structure_ready, "{traversal:?}");
            assert_eq!(
                readiness
                    .gates
                    .iter()
                    .find(|gate| gate.name == "ax_tree_complete")
                    .unwrap()
                    .status,
                expected_gate
            );
        }
    }

    #[test]
    fn post_send_empty_requires_positive_status_and_zero_length() {
        assert!(positively_empty_after_send(ComposerStatus::Empty, 0));
        for (status, draft_len) in [
            (ComposerStatus::Empty, 1),
            (ComposerStatus::NonEmpty, 0),
            (ComposerStatus::Absent, 0),
            (ComposerStatus::Unreadable, 0),
            (ComposerStatus::Ambiguous, 0),
        ] {
            assert!(!positively_empty_after_send(status, draft_len));
        }
    }

    #[test]
    fn missing_identity_or_unknown_version_fails_closed() {
        let input = AxReadinessInput {
            identity_count: 1,
            ..fixture_ready_input()
        };
        assert!(!evaluate(input).send_structure_ready);
        assert!(
            !evaluate(AxReadinessInput {
                app_version: None,
                ..input
            })
            .send_structure_ready
        );
    }

    #[test]
    fn blocked_and_ambiguous_structural_inputs_fail_closed() {
        let ready = fixture_ready_input();
        for input in [
            AxReadinessInput {
                locked: true,
                ..ready
            },
            AxReadinessInput {
                trusted: false,
                ..ready
            },
            AxReadinessInput {
                app_running: false,
                ..ready
            },
            AxReadinessInput {
                app_version: Some("4.3.0"),
                ..ready
            },
            AxReadinessInput {
                identity_count: 1,
                ..ready
            },
            AxReadinessInput {
                selected_count: 2,
                ..ready
            },
            AxReadinessInput {
                composer_status: ComposerStatus::NonEmpty,
                ..ready
            },
            AxReadinessInput {
                send_controls: 0,
                ..ready
            },
            AxReadinessInput {
                send_controls: 2,
                ..ready
            },
        ] {
            assert!(!evaluate(input).send_structure_ready, "{input:?}");
        }
    }

    #[test]
    fn composer_requires_positive_empty_observation() {
        let ready = fixture_ready_input();
        assert!(evaluate(ready).send_structure_ready);
        for (status, expected_gate) in [
            (ComposerStatus::NonEmpty, GateStatus::Blocked),
            (ComposerStatus::Absent, GateStatus::Unverified),
            (ComposerStatus::Unreadable, GateStatus::Unverified),
            (ComposerStatus::Ambiguous, GateStatus::Unverified),
        ] {
            let readiness = evaluate(AxReadinessInput {
                composer_status: status,
                ..ready
            });
            assert!(!readiness.send_structure_ready, "{status:?}");
            assert_eq!(
                readiness
                    .gates
                    .iter()
                    .find(|gate| gate.name == "composer_empty")
                    .unwrap()
                    .status,
                expected_gate
            );
        }
    }

    #[test]
    fn every_visible_row_must_be_represented_and_identified() {
        let ready = fixture_ready_input();
        let with_textless_visible_row = AxReadinessInput {
            visible_row_count: 3,
            ..ready
        };
        let readiness = evaluate(with_textless_visible_row);
        assert!(!readiness.send_structure_ready);
        assert_eq!(
            readiness
                .gates
                .iter()
                .find(|gate| gate.name == "all_visible_rows_represented_and_have_identity")
                .unwrap()
                .status,
            GateStatus::Blocked
        );
    }

    #[test]
    fn recovery_transitions_are_bounded_and_terminal_on_failure_or_budget() {
        let mut invalid = RecoveryTracker::new();
        assert!(!invalid.advance(RecoverySignal::BeginRecovery));
        assert_eq!(invalid.state(), RecoveryState::Unverified);
        assert_eq!(invalid.transitions(), 0);

        let mut recovery = RecoveryTracker::new();
        assert!(recovery.advance(RecoverySignal::ObserveBlocked));
        assert_eq!(recovery.state(), RecoveryState::Blocked);
        assert!(recovery.advance(RecoverySignal::BeginRecovery));
        assert_eq!(recovery.state(), RecoveryState::Recovering);
        assert!(recovery.advance(RecoverySignal::RecoverySucceeded));
        assert_eq!(recovery.state(), RecoveryState::Ready);
        assert!(recovery.advance(RecoverySignal::ObserveBlocked));
        assert!(recovery.advance(RecoverySignal::BeginRecovery));
        assert!(recovery.advance(RecoverySignal::RecoverySucceeded));

        let mut repeated = RecoveryTracker::new();
        assert!(repeated.advance(RecoverySignal::ObserveReady));
        for _ in 0..(MAX_RECOVERY_TRANSITIONS as usize + 5) {
            assert!(repeated.advance(RecoverySignal::ObserveReady));
        }
        assert_eq!(repeated.state(), RecoveryState::Ready);
        assert_eq!(repeated.transitions(), 1);

        assert!(repeated.advance(RecoverySignal::ObserveBlocked));
        for _ in 0..4 {
            assert!(repeated.advance(RecoverySignal::ObserveBlocked));
        }
        assert_eq!(repeated.transitions(), 2);

        let mut budgeted = RecoveryTracker::new();
        for signal in [
            RecoverySignal::ObserveBlocked,
            RecoverySignal::BeginRecovery,
            RecoverySignal::RecoverySucceeded,
            RecoverySignal::ObserveBlocked,
            RecoverySignal::BeginRecovery,
            RecoverySignal::RecoverySucceeded,
            RecoverySignal::ObserveBlocked,
            RecoverySignal::BeginRecovery,
        ] {
            assert!(budgeted.advance(signal));
        }
        assert_eq!(budgeted.transitions(), MAX_RECOVERY_TRANSITIONS);
        assert!(!budgeted.advance(RecoverySignal::RecoverySucceeded));
        assert_eq!(budgeted.state(), RecoveryState::Failed);
        assert_eq!(budgeted.transitions(), MAX_RECOVERY_TRANSITIONS);

        let mut failed = RecoveryTracker::new();
        assert!(failed.advance(RecoverySignal::ObserveBlocked));
        assert!(failed.advance(RecoverySignal::BeginRecovery));
        assert!(failed.advance(RecoverySignal::RecoveryFailed));
        assert_eq!(failed.state(), RecoveryState::Failed);
        assert!(!failed.advance(RecoverySignal::ObserveReady));
    }
}
