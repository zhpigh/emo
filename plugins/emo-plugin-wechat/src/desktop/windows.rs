//! Windows UI Automation (UIA) trait seam for personal WeChat desktop.
//!
//! Planned native Windows implementation:
//! - Window discovery via `EnumWindows` / `GetWindowThreadProcessId` matching `WeChat.exe` / `Weixin.exe`.
//! - UIA semantic tree (`IUIAutomation`) for direct conversation list, contacts, and message list access,
//!   with `PrintWindow` (`PW_RENDERFULLCONTENT`) + `Windows.Media.Ocr` fallback for Qt6/custom-drawn panes.
//! - Zero-focus background read via UIA patterns & offscreen `PrintWindow`.

use crate::desktop::{
    CaptureOptions, DesktopError, DesktopNotification, DesktopReadiness, DesktopSnapshot,
    FrameFingerprint, MiniProgramOutcome, MomentsActionOutcome, MomentsBrowseResult,
    WeChatDesktopBackend,
};

#[derive(Debug, Default)]
pub struct WindowsWeChatBackend;

impl WindowsWeChatBackend {
    pub fn new() -> Self {
        Self
    }
}

impl WeChatDesktopBackend for WindowsWeChatBackend {
    fn inspect_readiness(&self) -> DesktopReadiness {
        DesktopReadiness {
            platform: "windows-uia",
            ..Default::default()
        }
    }

    fn capture_snapshot(&self, _opts: CaptureOptions) -> Result<DesktopSnapshot, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed; compile/run on macOS or use EMO_WECHAT_MODE=mock".into(),
        ))
    }

    fn capture_frame_fingerprint(&self) -> Result<FrameFingerprint, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }

    fn poll_notifications(&self) -> Vec<DesktopNotification> {
        Vec::new()
    }

    fn read_active_chat_header(&self) -> Result<Option<String>, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }

    fn select_conversation(&self, _target_title: &str) -> Result<Option<String>, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }

    fn deliver_text_to_active_chat(&self, _text: &str) -> Result<(), DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }

    fn browse_moments(&self, _limit: usize) -> Result<MomentsBrowseResult, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }

    fn like_moments_post(
        &self,
        _post_id: &str,
        _author: Option<&str>,
    ) -> Result<MomentsActionOutcome, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }

    fn open_miniprogram(
        &self,
        _name: &str,
        _app_id: Option<&str>,
    ) -> Result<MiniProgramOutcome, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }

    fn activate_for_locate(&self) -> Result<DesktopReadiness, DesktopError> {
        Err(DesktopError::UnsupportedPlatform(
            "Windows UIA WeChat backend seam is stubbed".into(),
        ))
    }
}
