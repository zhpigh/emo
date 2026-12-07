use emo_core::{DesktopConnectorState, DesktopFailure, DesktopReasonCode, SecretBytes};

use crate::model::{DesktopUi, UiObservation};

pub(crate) struct UnsupportedUi;

impl DesktopUi for UnsupportedUi {
    fn observe(&self) -> UiObservation {
        UiObservation::blocked(
            DesktopConnectorState::Error,
            DesktopReasonCode::UnsupportedHost,
        )
    }

    fn polls_for_messages(&self) -> bool {
        false
    }

    fn set_draft(&self, _target_id: &str, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(unsupported())
    }

    fn click_send(
        &self,
        _target_id: &str,
        _expected_draft: &SecretBytes,
    ) -> Result<(), DesktopFailure> {
        Err(unsupported())
    }

    fn clear_draft(&self, _target_id: &str) -> Result<(), DesktopFailure> {
        Err(unsupported())
    }
}

fn unsupported() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::UnsupportedHost,
    )
}
