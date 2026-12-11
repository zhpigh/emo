//! Deterministic in-memory mock WeChat desktop backend for automated tests.
//!
//! Simulates a realistic 3-column WeChat desktop window (direct friends, groups,
//! unread badges, active chat messages, notifications, Moments feed, MiniPrograms)
//! as well as failure/safety scenarios (login QR required, permissions missing,
//! header verification mismatch fail-closed guard).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use emo_proto::{PluginContactKind, PluginConversationKind};
use serde_json::Value;

use crate::desktop::{
    BubbleBg, CaptureOptions, DesktopError, DesktopNotification, DesktopReadiness, DesktopSnapshot,
    FrameFingerprint, MiniProgramOutcome, MomentsActionOutcome, MomentsBrowseResult, MomentsPost,
    OcrBox, ParsedContact, WeChatDesktopBackend, contact_id_for_name, now_unix_ms,
    short_content_hash,
};

#[derive(Debug, Clone)]
pub struct MockConversation {
    pub title: String,
    pub kind: PluginConversationKind,
    pub unread_count: u32,
    pub group_member_count: Option<u32>,
    pub time_label: String,
    pub messages: Vec<MockMessage>,
}

#[derive(Debug, Clone)]
pub struct MockMessage {
    pub outgoing: bool,
    pub sender: Option<String>,
    pub text: String,
    pub time_label: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MockDeliveryRecord {
    pub target_header: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct MockState {
    pub readiness: DesktopReadiness,
    pub conversations: Vec<MockConversation>,
    pub extra_contacts: Vec<ParsedContact>,
    pub active_chat_title: Option<String>,
    pub pending_notifications: VecDeque<DesktopNotification>,
    pub moments_window_open: bool,
    pub moments_posts: Vec<MomentsPost>,
    pub opened_miniprograms: Vec<String>,
    pub delivered_messages: Vec<MockDeliveryRecord>,
    /// When set, `select_conversation` deliberately lands on this wrong header
    /// to test fail-closed target header verification!
    pub force_wrong_header_on_select: Option<String>,
    /// Tracks silent background auto-launch attempts in tests.
    pub auto_launch_attempts: usize,
    /// Whether `ensure_background_launched` succeeds in starting mock WeChat.
    pub auto_launch_succeeds: bool,
    /// Tracks explicit user-initiated `locate_target` foreground activations.
    pub activate_locate_calls: usize,
    /// Generation counter bumped whenever state changes, driving frame fingerprint diffs.
    pub revision: u64,
}

impl Default for MockState {
    fn default() -> Self {
        let mut conversations = vec![
            MockConversation {
                title: "Alice".into(),
                kind: PluginConversationKind::Direct,
                unread_count: 1,
                group_member_count: None,
                time_label: "14:23".into(),
                messages: vec![
                    MockMessage {
                        outgoing: false,
                        sender: Some("Alice".into()),
                        text: "Hey, ready for the demo?".into(),
                        time_label: Some("14:22".into()),
                    },
                    MockMessage {
                        outgoing: true,
                        sender: Some("self".into()),
                        text: "Yes, almost done!".into(),
                        time_label: None,
                    },
                ],
            },
            MockConversation {
                title: "Engineering".into(),
                kind: PluginConversationKind::Group,
                unread_count: 3,
                group_member_count: Some(12),
                time_label: "14:20".into(),
                messages: vec![MockMessage {
                    outgoing: false,
                    sender: Some("Bob".into()),
                    text: "Shipped personal WeChat v2".into(),
                    time_label: Some("14:20".into()),
                }],
            },
            MockConversation {
                title: "Bob".into(),
                kind: PluginConversationKind::Direct,
                unread_count: 0,
                group_member_count: None,
                time_label: "昨天".into(),
                messages: vec![MockMessage {
                    outgoing: false,
                    sender: Some("Bob".into()),
                    text: "See you tomorrow".into(),
                    time_label: Some("昨天".into()),
                }],
            },
        ];
        // Keep deterministic ordering
        let _ = &mut conversations;

        Self {
            readiness: DesktopReadiness {
                platform: "mock-desktop",
                accessibility_granted: true,
                screen_recording_granted: true,
                screen_locked: false,
                wechat_installed: true,
                wechat_running: true,
                wechat_pid: Some(42424),
                is_focused: false,
                main_window_id: Some(9001),
                window_x: 100.0,
                window_y: 80.0,
                window_width: 944.0,
                window_height: 618.0,
                login_required: false,
                moments_window_id: Some(9002),
                wechat_window_count: 2,
            },
            conversations,
            extra_contacts: vec![
                ParsedContact {
                    contact_id: contact_id_for_name("Carol", PluginContactKind::Friend),
                    display_name: "Carol".into(),
                    kind: PluginContactKind::Friend,
                    handle: None,
                    avatar: None,
                },
                ParsedContact {
                    contact_id: contact_id_for_name("Design Guild", PluginContactKind::Group),
                    display_name: "Design Guild".into(),
                    kind: PluginContactKind::Group,
                    handle: None,
                    avatar: None,
                },
            ],
            active_chat_title: Some("Alice".into()),
            pending_notifications: VecDeque::new(),
            moments_window_open: true,
            moments_posts: vec![
                MomentsPost {
                    post_id: "wx_moment_001".into(),
                    author: "Alice".into(),
                    text: "Morning coffee in Shanghai".into(),
                    time_label: Some("5分钟前".into()),
                    liked: false,
                },
                MomentsPost {
                    post_id: "wx_moment_002".into(),
                    author: "Bob".into(),
                    text: "Rust build green on first try".into(),
                    time_label: Some("1小时前".into()),
                    liked: false,
                },
            ],
            opened_miniprograms: Vec::new(),
            delivered_messages: Vec::new(),
            force_wrong_header_on_select: None,
            auto_launch_attempts: 0,
            auto_launch_succeeds: true,
            activate_locate_calls: 0,
            revision: 1,
        }
    }
}

#[derive(Clone)]
pub struct MockWeChatBackend {
    state: Arc<Mutex<MockState>>,
}

impl MockWeChatBackend {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState::default())),
        }
    }

    pub fn from_config_json(config: &Value) -> Self {
        let mut st = MockState::default();
        if let Some(login) = config.get("mock_login_required").and_then(Value::as_bool) {
            st.readiness.login_required = login;
        }
        if let Some(running) = config.get("mock_wechat_running").and_then(Value::as_bool) {
            st.readiness.wechat_running = running;
            if !running {
                st.readiness.wechat_pid = None;
                st.readiness.main_window_id = None;
            }
        }
        if let Some(installed) = config.get("mock_wechat_installed").and_then(Value::as_bool) {
            st.readiness.wechat_installed = installed;
        }
        if let Some(succeeds) = config
            .get("mock_auto_launch_succeeds")
            .and_then(Value::as_bool)
        {
            st.auto_launch_succeeds = succeeds;
        }
        if let Some(ax) = config
            .get("mock_accessibility_granted")
            .and_then(Value::as_bool)
        {
            st.readiness.accessibility_granted = ax;
        }
        if let Some(scr) = config
            .get("mock_screen_recording_granted")
            .and_then(Value::as_bool)
        {
            st.readiness.screen_recording_granted = scr;
        }
        if let Some(locked) = config.get("mock_screen_locked").and_then(Value::as_bool) {
            st.readiness.screen_locked = locked;
        }
        if let Some(wrong) = config
            .get("mock_force_wrong_header")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            st.force_wrong_header_on_select = Some(wrong.to_string());
        }
        if let Some(notifs) = config.get("mock_notifications").and_then(Value::as_array) {
            for n in notifs {
                if let (Some(title), Some(body)) = (
                    n.get("title").and_then(Value::as_str),
                    n.get("body").and_then(Value::as_str),
                ) {
                    st.pending_notifications.push_back(DesktopNotification {
                        title: title.to_string(),
                        body: body.to_string(),
                        timestamp_ms: now_unix_ms(),
                    });
                }
            }
        }
        Self {
            state: Arc::new(Mutex::new(st)),
        }
    }

    pub fn state(&self) -> Arc<Mutex<MockState>> {
        Arc::clone(&self.state)
    }

    /// Inject a simulated incoming message into a conversation (or create a new one)
    /// and bump the frame revision so the background monitor emits `Inbound`.
    pub fn inject_incoming(&self, chat_title: &str, sender: &str, text: &str, is_group: bool) {
        let mut st = self.state.lock().unwrap();
        let msg = MockMessage {
            outgoing: false,
            sender: Some(sender.to_string()),
            text: text.to_string(),
            time_label: Some("14:30".into()),
        };
        if let Some(conv) = st
            .conversations
            .iter_mut()
            .find(|c| c.title.eq_ignore_ascii_case(chat_title))
        {
            conv.unread_count += 1;
            conv.time_label = "14:30".into();
            conv.messages.push(msg);
        } else {
            st.conversations.insert(
                0,
                MockConversation {
                    title: chat_title.to_string(),
                    kind: if is_group {
                        PluginConversationKind::Group
                    } else {
                        PluginConversationKind::Direct
                    },
                    unread_count: 1,
                    group_member_count: if is_group { Some(5) } else { None },
                    time_label: "14:30".into(),
                    messages: vec![msg],
                },
            );
        }
        st.revision += 1;
    }

    /// Push a simulated OS Notification Center event.
    pub fn inject_notification(&self, title: &str, body: &str) {
        let mut st = self.state.lock().unwrap();
        st.pending_notifications.push_back(DesktopNotification {
            title: title.to_string(),
            body: body.to_string(),
            timestamp_ms: now_unix_ms(),
        });
    }

    pub fn delivered_records(&self) -> Vec<MockDeliveryRecord> {
        self.state.lock().unwrap().delivered_messages.clone()
    }

    pub fn set_force_wrong_header(&self, wrong: Option<&str>) {
        self.state.lock().unwrap().force_wrong_header_on_select = wrong.map(ToOwned::to_owned);
    }

    pub fn set_login_required(&self, required: bool) {
        let mut st = self.state.lock().unwrap();
        st.readiness.login_required = required;
        st.revision += 1;
    }

    pub fn set_wechat_running(&self, running: bool, installed: bool) {
        let mut st = self.state.lock().unwrap();
        st.readiness.wechat_running = running;
        st.readiness.wechat_installed = installed;
        if !running {
            st.readiness.wechat_pid = None;
            st.readiness.main_window_id = None;
        } else {
            st.readiness.wechat_pid = Some(42424);
            st.readiness.main_window_id = Some(9001);
        }
        st.revision += 1;
    }

    pub fn auto_launch_attempts(&self) -> usize {
        self.state.lock().unwrap().auto_launch_attempts
    }

    pub fn activate_locate_calls(&self) -> usize {
        self.state.lock().unwrap().activate_locate_calls
    }
}

impl Default for MockWeChatBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn render_mock_snapshot(st: &MockState) -> DesktopSnapshot {
    if st.readiness.login_required {
        return DesktopSnapshot {
            width: 560,
            height: 760,
            capture_ms: 4.5,
            ocr_ms: 12.0,
            used_sck: false,
            is_focused: st.readiness.is_focused,
            boxes: vec![
                OcrBox {
                    text: "扫码登录微信".into(),
                    x: 0.25,
                    y: 0.72,
                    w: 0.50,
                    h: 0.05,
                    confidence: 1.0,
                    bg: BubbleBg::Neutral,
                    avatar: None,
                },
                OcrBox {
                    text: "切换账号".into(),
                    x: 0.35,
                    y: 0.85,
                    w: 0.30,
                    h: 0.04,
                    confidence: 1.0,
                    bg: BubbleBg::Neutral,
                    avatar: None,
                },
            ],
            red_badge_ys: Vec::new(),
        };
    }

    let mut boxes = vec![OcrBox {
        text: "搜索".into(),
        x: 0.103,
        y: 0.038,
        w: 0.025,
        h: 0.020,
        confidence: 1.0,
        bg: BubbleBg::Neutral,
        avatar: None,
    }];
    let mut red_badge_ys = Vec::new();

    for (i, conv) in st.conversations.iter().take(8).enumerate() {
        let y = 0.120 + (i as f64) * 0.105;
        let title_str = match conv.group_member_count {
            Some(n) if conv.kind == PluginConversationKind::Group => {
                format!("{} ({n})", conv.title)
            }
            _ => conv.title.clone(),
        };
        boxes.push(OcrBox {
            text: title_str,
            x: 0.124,
            y,
            w: 0.120,
            h: 0.026,
            confidence: 1.0,
            bg: BubbleBg::Neutral,
            avatar: None,
        });
        boxes.push(OcrBox {
            text: conv.time_label.clone(),
            x: 0.276,
            y: y + 0.004,
            w: 0.031,
            h: 0.015,
            confidence: 1.0,
            bg: BubbleBg::Neutral,
            avatar: None,
        });
        if let Some(last) = conv.messages.last() {
            let mut preview = if conv.kind == PluginConversationKind::Group && !last.outgoing {
                format!(
                    "{}: {}",
                    last.sender.as_deref().unwrap_or("Member"),
                    last.text
                )
            } else {
                last.text.clone()
            };
            if conv.unread_count > 1 {
                preview = format!("[{}条] {preview}", conv.unread_count);
            }
            boxes.push(OcrBox {
                text: preview,
                x: 0.124,
                y: y + 0.034,
                w: 0.150,
                h: 0.021,
                confidence: 1.0,
                bg: BubbleBg::Neutral,
                avatar: None,
            });
        }
        if conv.unread_count > 0 {
            red_badge_ys.push(y + 0.005);
        }
    }

    if let Some(ref active_title) = st.active_chat_title {
        let active_conv = st
            .conversations
            .iter()
            .find(|c| c.title.eq_ignore_ascii_case(active_title));
        let header_text = match active_conv.and_then(|c| c.group_member_count) {
            Some(n) => format!("{active_title} ({n})"),
            None => active_title.clone(),
        };
        boxes.push(OcrBox {
            text: header_text,
            x: 0.334,
            y: 0.033,
            w: 0.200,
            h: 0.024,
            confidence: 1.0,
            bg: BubbleBg::Neutral,
            avatar: None,
        });

        if let Some(conv) = active_conv {
            let mut y = 0.130;
            for msg in conv.messages.iter().rev().take(6).rev() {
                if let Some(ref ts) = msg.time_label {
                    boxes.push(OcrBox {
                        text: ts.clone(),
                        x: 0.640,
                        y,
                        w: 0.038,
                        h: 0.018,
                        confidence: 1.0,
                        bg: BubbleBg::Neutral,
                        avatar: None,
                    });
                    y += 0.045;
                }
                if msg.outgoing {
                    boxes.push(OcrBox {
                        text: msg.text.clone(),
                        x: 0.720,
                        y,
                        w: 0.200,
                        h: 0.027,
                        confidence: 1.0,
                        bg: BubbleBg::Green,
                        avatar: None,
                    });
                    y += 0.068;
                } else {
                    if conv.kind == PluginConversationKind::Group
                        && let Some(ref sender) = msg.sender
                    {
                        boxes.push(OcrBox {
                            text: sender.clone(),
                            x: 0.391,
                            y,
                            w: 0.040,
                            h: 0.019,
                            confidence: 1.0,
                            bg: BubbleBg::Neutral,
                            avatar: None,
                        });
                        y += 0.028;
                    }
                    boxes.push(OcrBox {
                        text: msg.text.clone(),
                        x: 0.404,
                        y,
                        w: 0.320,
                        h: 0.027,
                        confidence: 1.0,
                        bg: BubbleBg::Neutral,
                        avatar: None,
                    });
                    y += 0.068;
                }
            }
        }
    }

    boxes.push(OcrBox {
        text: "发送".into(),
        x: 0.936,
        y: 0.933,
        w: 0.025,
        h: 0.022,
        confidence: 1.0,
        bg: BubbleBg::Neutral,
        avatar: None,
    });

    DesktopSnapshot {
        width: 1888,
        height: 1236,
        capture_ms: 8.5,
        ocr_ms: 24.0,
        used_sck: false,
        is_focused: st.readiness.is_focused,
        boxes,
        red_badge_ys,
    }
}

impl WeChatDesktopBackend for MockWeChatBackend {
    fn inspect_readiness(&self) -> DesktopReadiness {
        self.state.lock().unwrap().readiness.clone()
    }

    fn ensure_background_launched(&self) -> Result<DesktopReadiness, DesktopError> {
        let mut st = self.state.lock().unwrap();
        if st.readiness.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if st.readiness.wechat_running {
            return Ok(st.readiness.clone());
        }
        if !st.readiness.wechat_installed {
            return Err(DesktopError::WeChatNotRunning);
        }
        st.auto_launch_attempts += 1;
        if st.auto_launch_succeeds {
            st.readiness.wechat_running = true;
            st.readiness.wechat_pid = Some(42424);
            st.readiness.main_window_id = Some(9001);
            // Silent background launch must NEVER steal foreground focus!
            st.readiness.is_focused = false;
            st.revision += 1;
        }
        Ok(st.readiness.clone())
    }

    fn capture_snapshot(&self, _opts: CaptureOptions) -> Result<DesktopSnapshot, DesktopError> {
        let st = self.state.lock().unwrap();
        if st.readiness.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !st.readiness.screen_recording_granted {
            return Err(DesktopError::PermissionsMissing(
                "screen_recording not granted".into(),
            ));
        }
        if !st.readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        Ok(render_mock_snapshot(&st))
    }

    fn capture_frame_fingerprint(&self) -> Result<FrameFingerprint, DesktopError> {
        let st = self.state.lock().unwrap();
        if !st.readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        if st.readiness.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        let unread = st
            .conversations
            .iter()
            .filter(|c| c.unread_count > 0)
            .count() as u32;
        Ok(FrameFingerprint {
            full_hash: st.revision.wrapping_mul(0x9E37_79B9_7F4A_7C15),
            conv_list_hash: st.revision.wrapping_mul(0xBF58_476D_1CE4_E5B9),
            chat_pane_hash: st.revision.wrapping_mul(0x94D0_49BB_1331_11EB),
            unread_badge_count: unread,
            width: 1888,
            height: 1236,
            capture_ms: 3.2,
            used_sck: false,
        })
    }

    fn poll_notifications(&self) -> Vec<DesktopNotification> {
        let mut st = self.state.lock().unwrap();
        st.pending_notifications.drain(..).collect()
    }

    fn read_active_chat_header(&self) -> Result<Option<String>, DesktopError> {
        let st = self.state.lock().unwrap();
        if !st.readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        Ok(st.active_chat_title.clone().map(|title| {
            let group_cnt = st
                .conversations
                .iter()
                .find(|c| c.title.eq_ignore_ascii_case(&title))
                .and_then(|c| c.group_member_count);
            match group_cnt {
                Some(n) => format!("{title} ({n})"),
                None => title,
            }
        }))
    }

    fn select_conversation(&self, target_title: &str) -> Result<Option<String>, DesktopError> {
        let mut st = self.state.lock().unwrap();
        if !st.readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        if !st.readiness.accessibility_granted {
            return Err(DesktopError::PermissionsMissing(
                "accessibility not granted".into(),
            ));
        }
        if let Some(forced_wrong) = st.force_wrong_header_on_select.clone() {
            st.active_chat_title = Some(forced_wrong.clone());
            return Ok(Some(forced_wrong));
        }
        if let Some(conv) = st
            .conversations
            .iter()
            .find(|c| c.title.eq_ignore_ascii_case(target_title))
        {
            let title = conv.title.clone();
            let header = match conv.group_member_count {
                Some(n) => format!("{title} ({n})"),
                None => title.clone(),
            };
            st.active_chat_title = Some(title);
            st.revision += 1;
            return Ok(Some(header));
        }
        if let Some(ct) = st
            .extra_contacts
            .iter()
            .find(|c| c.display_name.eq_ignore_ascii_case(target_title))
        {
            let title = ct.display_name.clone();
            let kind = match ct.kind {
                PluginContactKind::Group => PluginConversationKind::Group,
                PluginContactKind::Friend => PluginConversationKind::Direct,
                PluginContactKind::Other => PluginConversationKind::Channel,
            };
            st.conversations.push(MockConversation {
                title: title.clone(),
                kind,
                unread_count: 0,
                group_member_count: None,
                time_label: "刚刚".into(),
                messages: Vec::new(),
            });
            st.active_chat_title = Some(title.clone());
            st.revision += 1;
            return Ok(Some(title));
        }
        // Not found -> leave active chat unchanged (will fail closed on header verification).
        Ok(st.active_chat_title.clone())
    }

    fn deliver_text_to_active_chat(&self, text: &str) -> Result<(), DesktopError> {
        let mut st = self.state.lock().unwrap();
        let active = st
            .active_chat_title
            .clone()
            .ok_or(DesktopError::WindowNotFound)?;
        st.delivered_messages.push(MockDeliveryRecord {
            target_header: active.clone(),
            text: text.to_string(),
        });
        if let Some(conv) = st
            .conversations
            .iter_mut()
            .find(|c| c.title.eq_ignore_ascii_case(&active))
        {
            conv.messages.push(MockMessage {
                outgoing: true,
                sender: Some("self".into()),
                text: text.to_string(),
                time_label: Some("刚刚".into()),
            });
            conv.unread_count = 0;
        }
        st.revision += 1;
        Ok(())
    }

    fn browse_moments(&self, limit: usize) -> Result<MomentsBrowseResult, DesktopError> {
        let st = self.state.lock().unwrap();
        if !st.readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        if !st.moments_window_open {
            return Ok(MomentsBrowseResult {
                window_open: false,
                posts: Vec::new(),
                capture_ms: 0,
                ocr_ms: 0,
                hint: Some("Moments window is closed".into()),
            });
        }
        let posts = st
            .moments_posts
            .iter()
            .take(limit.clamp(1, 50))
            .cloned()
            .collect();
        Ok(MomentsBrowseResult {
            window_open: true,
            posts,
            capture_ms: 6,
            ocr_ms: 15,
            hint: None,
        })
    }

    fn like_moments_post(
        &self,
        post_id: &str,
        author: Option<&str>,
    ) -> Result<MomentsActionOutcome, DesktopError> {
        let mut st = self.state.lock().unwrap();
        let post = st
            .moments_posts
            .iter_mut()
            .find(|p| {
                p.post_id == post_id || author.is_some_and(|a| p.author.eq_ignore_ascii_case(a))
            })
            .ok_or_else(|| DesktopError::ActionUnavailable("Moments post_id not found".into()))?;
        post.liked = true;
        Ok(MomentsActionOutcome {
            post_id: post.post_id.clone(),
            liked: true,
            detail: "liked Moments post in mock desktop backend".into(),
        })
    }

    fn open_miniprogram(
        &self,
        name: &str,
        _app_id: Option<&str>,
    ) -> Result<MiniProgramOutcome, DesktopError> {
        let mut st = self.state.lock().unwrap();
        if !st.readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        st.opened_miniprograms.push(name.to_string());
        Ok(MiniProgramOutcome {
            opened: true,
            target_hash: short_content_hash(&["miniprogram", name]),
            detail: "opened MiniProgram in mock desktop backend".into(),
        })
    }

    fn list_extra_contacts(&self) -> Vec<ParsedContact> {
        let st = self.state.lock().unwrap();
        let mut map = BTreeMap::new();
        for c in &st.extra_contacts {
            map.insert(c.contact_id.clone(), c.clone());
        }
        map.into_values().collect()
    }

    fn activate_for_locate(&self) -> Result<DesktopReadiness, DesktopError> {
        let mut st = self.state.lock().unwrap();
        if st.readiness.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !st.readiness.wechat_running {
            if !st.readiness.wechat_installed {
                return Err(DesktopError::WeChatNotRunning);
            }
            st.auto_launch_attempts += 1;
            if !st.auto_launch_succeeds {
                return Err(DesktopError::WeChatNotRunning);
            }
            st.readiness.wechat_running = true;
            st.readiness.wechat_pid = Some(42424);
            st.readiness.main_window_id = Some(9001);
            st.revision += 1;
        }
        if st.readiness.main_window_id.is_none()
            || st.readiness.window_width <= 0.0
            || st.readiness.window_height <= 0.0
        {
            return Err(DesktopError::WindowNotFound);
        }
        st.readiness.is_focused = true;
        st.activate_locate_calls += 1;
        Ok(st.readiness.clone())
    }
}
