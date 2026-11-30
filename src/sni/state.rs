//! 闪烁状态机（纯逻辑，无 I/O，可单测）。
//!
//! 与 Python 版 `sni.py` 的识别规则一一对应：
//! - 熄灭帧直接判为闪烁开始；
//! - 非空白帧则看 1.5s 窗口内是否出现「≥3 个样本、≥2 种签名」的交替；
//! - 超过 `blink_gap` 没有 `NewIcon` 判为闪烁结束；
//! - 启动阶段（`Unknown`）判出的闪烁只发 `Attached`，不算新消息。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniState {
    /// 刚 attach，尚未判定
    Unknown,
    /// 无未读
    Quiet,
    /// 有未读（正在闪烁）
    Blinking,
}

impl SniState {
    pub fn as_str(self) -> &'static str {
        match self {
            SniState::Unknown => "unknown",
            SniState::Quiet => "quiet",
            SniState::Blinking => "blinking",
        }
    }
}

impl std::fmt::Display for SniState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 对策略层输出的事件（等价 Python 的 `on_event(kind, info)`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SniEvent {
    Attached {
        state: SniState,
    },
    Detached {
        prev_state: SniState,
    },
    /// 未读开始
    Start,
    /// 未读结束
    End,
}

/// 一帧的最小识别信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSig {
    pub sig: String,
    pub blank: bool,
}

impl From<&crate::pixmap::Frame> for FrameSig {
    fn from(f: &crate::pixmap::Frame) -> Self {
        Self {
            sig: f.sig.clone(),
            blank: f.blank,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Timings {
    pub history_window: Duration,
    pub alternate_window: Duration,
    pub alternate_min_samples: usize,
    pub blink_gap: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            history_window: Duration::from_millis(2500),
            alternate_window: Duration::from_millis(1500),
            alternate_min_samples: 3,
            blink_gap: Duration::from_secs_f64(1.2),
        }
    }
}

struct HistEntry {
    t: Instant,
    sig: String,
}

pub struct BlinkMachine {
    state: SniState,
    timings: Timings,
    history: VecDeque<HistEntry>,
    last_signal: Option<Instant>,
    last_initial_sig: Option<String>,
}

impl BlinkMachine {
    pub fn new(timings: Timings) -> Self {
        Self {
            state: SniState::Unknown,
            timings,
            history: VecDeque::new(),
            last_signal: None,
            last_initial_sig: None,
        }
    }

    pub fn state(&self) -> SniState {
        self.state
    }

    /// 托盘项 attach：清历史、回到 Unknown，并根据首帧给出初始判定。
    ///
    /// 返回空 Vec 表示「还需要 600ms 后二次采样」。
    pub fn attach(&mut self, now: Instant, first: Option<FrameSig>) -> Vec<SniEvent> {
        self.history.clear();
        self.state = SniState::Unknown;
        self.last_initial_sig = None;
        // 与 Python 版的差异（修正）：把 attach 时刻记为最近信号，
        // 避免 gap 定时器在首个 NewIcon 之前把初始 blinking 误判为结束。
        self.last_signal = Some(now);

        match first {
            Some(f) if f.blank => {
                // 启动时正处于熄灭帧 -> 必然在闪烁，静默进入
                self.state = SniState::Blinking;
                vec![SniEvent::Attached { state: self.state }]
            }
            Some(f) => {
                self.last_initial_sig = Some(f.sig);
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    /// attach 后 600ms 的第二次采样，决定 Unknown → Blinking / Quiet。
    pub fn second_sample(&mut self, _now: Instant, f1: Option<FrameSig>) -> Vec<SniEvent> {
        if self.state != SniState::Unknown {
            return Vec::new();
        }
        let blinking = match &f1 {
            Some(f) => {
                f.blank
                    || self
                        .last_initial_sig
                        .as_ref()
                        .is_some_and(|prev| prev != &f.sig)
            }
            None => false,
        };
        self.state = if blinking {
            SniState::Blinking
        } else {
            SniState::Quiet
        };
        vec![SniEvent::Attached { state: self.state }]
    }

    /// 记录一次 `NewIcon`（仅用于 gap 判定）。
    pub fn on_signal(&mut self, now: Instant) {
        self.last_signal = Some(now);
    }

    /// 喂入一帧分类结果，返回可能产生的事件。
    pub fn feed(&mut self, now: Instant, f: FrameSig) -> Vec<SniEvent> {
        self.history.push_back(HistEntry {
            t: now,
            sig: f.sig.clone(),
        });
        while let Some(front) = self.history.front() {
            if now.saturating_duration_since(front.t) > self.timings.history_window {
                self.history.pop_front();
            } else {
                break;
            }
        }

        if self.state == SniState::Blinking {
            return Vec::new();
        }

        let mut start = f.blank;
        if !start {
            let window: Vec<&HistEntry> = self
                .history
                .iter()
                .filter(|h| now.saturating_duration_since(h.t) <= self.timings.alternate_window)
                .collect();
            let mut sigs: Vec<&str> = Vec::new();
            for h in &window {
                if !sigs.contains(&h.sig.as_str()) {
                    sigs.push(&h.sig);
                }
            }
            start = window.len() >= self.timings.alternate_min_samples && sigs.len() >= 2;
        }

        if !start {
            return Vec::new();
        }

        match self.state {
            SniState::Unknown => {
                // 启动阶段就已在闪烁：不算「新消息」
                self.state = SniState::Blinking;
                vec![SniEvent::Attached { state: self.state }]
            }
            SniState::Quiet => {
                self.state = SniState::Blinking;
                vec![SniEvent::Start]
            }
            SniState::Blinking => Vec::new(),
        }
    }

    /// gap 定时器：闪烁停止超过阈值则结束未读。
    pub fn gap_tick(&mut self, now: Instant) -> Vec<SniEvent> {
        if self.state != SniState::Blinking {
            return Vec::new();
        }
        let Some(last) = self.last_signal else {
            return Vec::new();
        };
        if now.saturating_duration_since(last) > self.timings.blink_gap {
            self.state = SniState::Quiet;
            vec![SniEvent::End]
        } else {
            Vec::new()
        }
    }

    /// 托盘项消失：清空状态并返回 `Detached`。
    pub fn detach(&mut self) -> Vec<SniEvent> {
        let prev = self.state;
        self.state = SniState::Unknown;
        self.history.clear();
        self.last_signal = None;
        self.last_initial_sig = None;
        vec![SniEvent::Detached { prev_state: prev }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(s: &str, blank: bool) -> FrameSig {
        FrameSig {
            sig: s.to_string(),
            blank,
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn attach_on_blank_frame_is_blinking_silently() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        let ev = m.attach(t0, Some(sig("blank", true)));
        assert_eq!(m.state(), SniState::Blinking);
        assert_eq!(
            ev,
            vec![SniEvent::Attached {
                state: SniState::Blinking
            }]
        );
    }

    #[test]
    fn second_sample_same_icon_is_quiet() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        assert!(m.attach(t0, Some(sig("icon", false))).is_empty());
        let ev = m.second_sample(t0 + ms(600), Some(sig("icon", false)));
        assert_eq!(m.state(), SniState::Quiet);
        assert_eq!(
            ev,
            vec![SniEvent::Attached {
                state: SniState::Quiet
            }]
        );
    }

    #[test]
    fn second_sample_different_icon_is_blinking() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("a", false)));
        let ev = m.second_sample(t0 + ms(600), Some(sig("b", false)));
        assert_eq!(m.state(), SniState::Blinking);
        assert_eq!(
            ev,
            vec![SniEvent::Attached {
                state: SniState::Blinking
            }]
        );
    }

    #[test]
    fn blank_frame_starts_from_quiet() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("icon", false)));
        m.second_sample(t0 + ms(600), Some(sig("icon", false)));

        let ev = m.feed(t0 + ms(1000), sig("blank", true));
        assert_eq!(m.state(), SniState::Blinking);
        assert_eq!(ev, vec![SniEvent::Start]);
    }

    #[test]
    fn three_alternating_samples_start_even_if_none_blank() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("icon", false)));
        m.second_sample(t0 + ms(600), Some(sig("icon", false)));

        assert!(m.feed(t0 + ms(1000), sig("a", false)).is_empty());
        assert!(m.feed(t0 + ms(1200), sig("b", false)).is_empty());
        let ev = m.feed(t0 + ms(1400), sig("a", false));
        assert_eq!(ev, vec![SniEvent::Start]);
    }

    #[test]
    fn two_alternating_samples_are_not_enough() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("icon", false)));
        m.second_sample(t0 + ms(600), Some(sig("icon", false)));

        assert!(m.feed(t0 + ms(1000), sig("a", false)).is_empty());
        assert!(m.feed(t0 + ms(1200), sig("b", false)).is_empty());
        assert_eq!(m.state(), SniState::Quiet);
    }

    #[test]
    fn samples_outside_alternate_window_do_not_count() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("icon", false)));
        m.second_sample(t0 + ms(600), Some(sig("icon", false)));

        m.feed(t0 + ms(1000), sig("a", false));
        m.feed(t0 + ms(2000), sig("b", false));
        // 第 1 个样本已经超出 1.5s 交替窗口
        assert!(m.feed(t0 + ms(2600), sig("a", false)).is_empty());
        assert_eq!(m.state(), SniState::Quiet);
    }

    #[test]
    fn gap_tick_ends_blinking() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("blank", true)));
        m.on_signal(t0 + ms(500));

        assert!(m.gap_tick(t0 + ms(1000)).is_empty());
        assert_eq!(m.state(), SniState::Blinking);

        let ev = m.gap_tick(t0 + ms(1800));
        assert_eq!(ev, vec![SniEvent::End]);
        assert_eq!(m.state(), SniState::Quiet);
    }

    #[test]
    fn startup_blink_detected_by_feed_is_not_start() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("icon", false)));
        // 二次采样尚未发生，帧先到了
        let ev = m.feed(t0 + ms(200), sig("blank", true));
        assert_eq!(
            ev,
            vec![SniEvent::Attached {
                state: SniState::Blinking
            }]
        );
    }

    #[test]
    fn feed_while_blinking_emits_nothing() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("blank", true)));
        assert!(m.feed(t0 + ms(500), sig("icon", false)).is_empty());
        assert!(m.feed(t0 + ms(1000), sig("blank", true)).is_empty());
        assert_eq!(m.state(), SniState::Blinking);
    }

    #[test]
    fn detach_reports_previous_state() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("blank", true)));
        assert_eq!(
            m.detach(),
            vec![SniEvent::Detached {
                prev_state: SniState::Blinking
            }]
        );
        assert_eq!(m.state(), SniState::Unknown);
    }

    #[test]
    fn history_is_pruned() {
        let t0 = Instant::now();
        let mut m = BlinkMachine::new(Timings::default());
        m.attach(t0, Some(sig("icon", false)));
        m.second_sample(t0 + ms(600), Some(sig("icon", false)));
        m.feed(t0 + ms(700), sig("a", false));
        assert_eq!(m.history.len(), 1);
        m.feed(t0 + ms(4000), sig("b", false));
        assert_eq!(m.history.len(), 1, "旧样本应被清理");
    }
}
