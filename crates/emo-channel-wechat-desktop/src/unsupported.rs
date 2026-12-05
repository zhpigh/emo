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

    fn set_draft(&self, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(unsupported())
    }

    fn click_send(&self) -> Result<(), DesktopFailure> {
        Err(unsupported())
    }
}

fn unsupported() -> DesktopFailure {
    DesktopFailure::new(
        DesktopConnectorState::Error,
        DesktopReasonCode::UnsupportedHost,
    )
}
