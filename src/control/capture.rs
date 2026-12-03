use super::{Control, KeyEvent, KeyValue, ServerFrame};
use crate::OsCode;
use anyhow::{Result, ensure};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU8;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CaptureEnd {
    Stopped,
    Expired,
    Disconnected,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CapturePhase {
    Down,
    Up,
}

pub(super) struct Capture {
    session: u64,
    generation: u64,
    idle: Duration,
    deadline: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PhysicalKey {
    Named(OsCode, Option<NonZeroU8>),
    #[cfg(target_os = "macos")]
    Hid {
        device: u64,
        page: u32,
        usage: u32,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyRoute {
    Forwarded,
    Captured,
    Suppressed,
}

impl Control {
    pub(super) fn start_capture(&mut self, session: u64, idle_ms: u64) -> Result<()> {
        ensure!(
            (1..=30_000).contains(&idle_ms),
            "idle_ms must be in 1..=30000"
        );
        let now = Instant::now();
        self.expire_capture(now);
        ensure!(self.capture.is_none(), "capture is already active");
        let generation = self
            .generation
            .ok_or_else(|| anyhow::anyhow!("install a build before capturing"))?;
        let idle = Duration::from_millis(idle_ms);
        self.capture = Some(Capture {
            session,
            generation,
            idle,
            deadline: now + idle,
        });
        Ok(())
    }

    pub(super) fn stop_capture(&mut self, session: u64) -> Result<()> {
        self.expire_capture(Instant::now());
        ensure!(
            self.capture
                .as_ref()
                .is_none_or(|capture| capture.session == session),
            "another capture session is active"
        );
        self.end_capture(CaptureEnd::Stopped);
        Ok(())
    }

    pub(crate) fn end_capture(&mut self, reason: CaptureEnd) {
        let Some(capture) = self.capture.take() else {
            return;
        };
        for route in self.held_keys.values_mut() {
            if *route == KeyRoute::Captured {
                *route = KeyRoute::Suppressed;
            }
        }
        self.emit(ServerFrame::CaptureEnded {
            session: capture.session,
            generation: capture.generation,
            reason,
        });
    }

    pub(crate) fn capture_timeout(&mut self) -> Option<Duration> {
        let now = Instant::now();
        self.expire_capture(now);
        self.capture.as_ref().map(|capture| capture.deadline - now)
    }

    fn expire_capture(&mut self, now: Instant) {
        if self
            .capture
            .as_ref()
            .is_some_and(|capture| now >= capture.deadline)
        {
            self.end_capture(CaptureEnd::Expired);
        }
    }

    pub(crate) fn capture_key(&mut self, event: &KeyEvent) -> bool {
        if event.code.is_mouse_code() || event.code.is_gamepad_code() {
            return false;
        }
        self.route_key(
            PhysicalKey::Named(event.code, event.device_id()),
            event.value,
            || key_name_and_code(event.code),
        )
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn capture_hid_key(
        &mut self,
        event: crate::oskbd::InputEvent,
        key: Option<&KeyEvent>,
    ) -> bool {
        // A seized HID device can supply non-key elements too. For usages
        // the Kanata table cannot name, keep pointer input on its normal path.
        let value = match key {
            Some(key) => key.value,
            None if matches!(
                (event.page, event.code),
                (0x07 | 0x0c | 0xff | 0xff00..=0xffff, _) | (0x01, 0x80..=0x9f)
            ) =>
            {
                match event.value {
                    0 => KeyValue::Release,
                    1 => KeyValue::Press,
                    _ => return false,
                }
            }
            None => return false,
        };
        self.route_key(
            PhysicalKey::Hid {
                device: event.device_hash,
                page: event.page,
                usage: event.code,
            },
            value,
            || {
                key.map_or_else(
                    || (format!("hid:{:x}:{:x}", event.page, event.code), event.code),
                    |key| key_name_and_code(key.code),
                )
            },
        )
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn clear_held_hid_keys(&mut self) {
        self.held_keys
            .retain(|key, _| !matches!(key, PhysicalKey::Hid { .. }));
    }

    fn route_key(
        &mut self,
        physical: PhysicalKey,
        value: KeyValue,
        wire_key: impl FnOnce() -> (String, u32),
    ) -> bool {
        let now = Instant::now();
        self.expire_capture(now);
        let mut report = None;
        let route = match value {
            KeyValue::Press => *self.held_keys.entry(physical).or_insert_with(|| {
                if self.capture.is_some() {
                    report = Some(CapturePhase::Down);
                    KeyRoute::Captured
                } else {
                    KeyRoute::Forwarded
                }
            }),
            KeyValue::Release => {
                let route = self
                    .held_keys
                    .remove(&physical)
                    .unwrap_or(KeyRoute::Forwarded);
                if route == KeyRoute::Captured {
                    report = Some(CapturePhase::Up);
                }
                route
            }
            KeyValue::Repeat => self
                .held_keys
                .get(&physical)
                .copied()
                .unwrap_or(KeyRoute::Forwarded),
            KeyValue::Tap | KeyValue::WakeUp => KeyRoute::Forwarded,
        };
        if let Some(phase) = report
            && let Some(capture) = &mut self.capture
        {
            capture.deadline = now + capture.idle;
            let (key, code) = wire_key();
            let frame = ServerFrame::CaptureKey {
                session: capture.session,
                generation: capture.generation,
                key,
                code,
                phase,
            };
            self.emit(frame);
        }
        // A release follows its original press. A hardware repeat of a
        // pre-held key stays quiet for the duration of the recording.
        route != KeyRoute::Forwarded
            || (self.capture.is_some() && matches!(value, KeyValue::Press | KeyValue::Repeat))
    }
}

fn key_name_and_code(code: OsCode) -> (String, u32) {
    (code.to_string().to_lowercase(), u32::from(code.as_u16()))
}

pub(super) type HeldKeys = FxHashMap<PhysicalKey, KeyRoute>;
