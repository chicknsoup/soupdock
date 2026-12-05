//! Pure focus timer & Pomodoro state machine for the Dynamic Island.
//!
//! Platform-independent so all timing transitions, pause/resume drift freedom,
//! snooze, Pomodoro cycle logic, and 10-second safety countdown for power actions
//! can be verified directly by unit tests.

use std::time::{Duration, Instant};

const MIN_MINUTES: u32 = 1;
const MAX_MINUTES: u32 = 120;
pub const POWER_GRACE_SECS: u64 = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimerAction {
    #[default]
    Notify,
    Beep,
    PauseMedia,
    MuteAudio,
    LockScreen,
    OpenApp,
    Sleep,
    Hibernate,
    SignOut,
    Restart,
    ShutDown,
}

impl TimerAction {
    pub const ALL: [Self; 11] = [
        Self::Notify,
        Self::Beep,
        Self::PauseMedia,
        Self::MuteAudio,
        Self::LockScreen,
        Self::OpenApp,
        Self::Sleep,
        Self::Hibernate,
        Self::SignOut,
        Self::Restart,
        Self::ShutDown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Notify => "Notify",
            Self::Beep => "Beep",
            Self::PauseMedia => "Pause Media",
            Self::MuteAudio => "Mute Audio",
            Self::LockScreen => "Lock Screen",
            Self::OpenApp => "Open App",
            Self::Sleep => "Sleep",
            Self::Hibernate => "Hibernate",
            Self::SignOut => "Sign Out",
            Self::Restart => "Restart",
            Self::ShutDown => "Shut Down",
        }
    }

    /// Power actions require a 10-second cancelable countdown before executing
    /// so unsaved work is never lost unexpectedly.
    pub fn requires_grace_countdown(self) -> bool {
        matches!(
            self,
            Self::Sleep | Self::Hibernate | Self::SignOut | Self::Restart | Self::ShutDown
        )
    }

    pub fn cycle(self, delta: i8) -> Self {
        let pos = Self::ALL.iter().position(|&a| a == self).unwrap_or(0) as isize;
        let step = if delta >= 0 { 1 } else { -1 };
        let next = (pos + step).rem_euclid(Self::ALL.len() as isize) as usize;
        Self::ALL[next]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerEvent {
    None,
    /// A power action entered its 10-second safety countdown; expand Island with Cancel button.
    GraceStarted(TimerAction),
    /// Execute this action now (immediately for safe actions, or after 10s grace for power actions).
    Execute(TimerAction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerMode {
    Countdown,
    Pomodoro {
        work_min: u32,
        short_break_min: u32,
        long_break_min: u32,
        cycle: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PomodoroPhase {
    Work,
    ShortBreak,
    LongBreak,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerState {
    Idle,
    Running {
        started_at: Instant,
        initial_remaining: Duration,
    },
    Paused {
        remaining: Duration,
    },
    /// 10-second cancelable safety window before executing a destructive power action.
    PendingAction {
        action: TimerAction,
        started_at: Instant,
        grace: Duration,
    },
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusTimer {
    pub mode: TimerMode,
    pub phase: PomodoroPhase,
    pub state: TimerState,
    pub on_finish: TimerAction,
    pub total: Duration,
    pub selected_minutes: u32,
}

impl Default for FocusTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl FocusTimer {
    pub fn new() -> Self {
        let selected_minutes = 25;
        Self {
            mode: TimerMode::Countdown,
            phase: PomodoroPhase::Work,
            state: TimerState::Idle,
            on_finish: TimerAction::Notify,
            total: Duration::from_secs(u64::from(selected_minutes) * 60),
            selected_minutes,
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(
            self.state,
            TimerState::Running { .. } | TimerState::PendingAction { .. }
        )
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, TimerState::Finished)
    }

    pub fn pending_action(&self, now: Instant) -> Option<(TimerAction, u64)> {
        match self.state {
            TimerState::PendingAction {
                action,
                started_at,
                grace,
            } => {
                let rem = grace.saturating_sub(now.saturating_duration_since(started_at));
                Some((action, rem.as_secs()))
            }
            _ => None,
        }
    }

    /// True when the timer should surface on the compact Dynamic Island pill.
    pub fn is_active(&self) -> bool {
        !matches!(self.state, TimerState::Idle)
    }

    pub fn remaining(&self, now: Instant) -> Duration {
        match self.state {
            TimerState::Idle => self.total,
            TimerState::Running {
                started_at,
                initial_remaining,
            } => initial_remaining.saturating_sub(now.saturating_duration_since(started_at)),
            TimerState::Paused { remaining } => remaining,
            TimerState::PendingAction {
                started_at, grace, ..
            } => grace.saturating_sub(now.saturating_duration_since(started_at)),
            TimerState::Finished => Duration::ZERO,
        }
    }

    /// Elapsed fraction in `0.0..=1.0`.
    pub fn progress(&self, now: Instant) -> f32 {
        match self.state {
            TimerState::PendingAction {
                started_at, grace, ..
            } => {
                let total = grace.as_secs_f32();
                if total <= 0.0 {
                    1.0
                } else {
                    let rem = grace
                        .saturating_sub(now.saturating_duration_since(started_at))
                        .as_secs_f32();
                    ((total - rem) / total).clamp(0.0, 1.0)
                }
            }
            TimerState::Finished => 1.0,
            _ => {
                let total = self.total.as_secs_f32();
                if total <= 0.0 {
                    return 0.0;
                }
                let rem = self.remaining(now).as_secs_f32();
                ((total - rem) / total).clamp(0.0, 1.0)
            }
        }
    }

    pub fn format_mm_ss(&self, now: Instant) -> String {
        let secs = self.remaining(now).as_secs();
        let mins = secs / 60;
        let rem_secs = secs % 60;
        format!("{mins:02}:{rem_secs:02}")
    }

    pub fn cycle_action(&mut self, delta: i8) {
        self.on_finish = self.on_finish.cycle(delta);
    }

    pub fn cancel_pending_action(&mut self) {
        if matches!(self.state, TimerState::PendingAction { .. }) {
            self.reset();
        }
    }

    pub fn set_preset(&mut self, minutes: u32) {
        let clamped = minutes.clamp(MIN_MINUTES, MAX_MINUTES);
        self.selected_minutes = clamped;
        self.total = Duration::from_secs(u64::from(clamped) * 60);
        self.state = TimerState::Idle;
    }

    pub fn adjust_minutes(&mut self, delta: i32) {
        if !matches!(self.state, TimerState::Idle | TimerState::Paused { .. }) {
            return;
        }
        let next = (self.selected_minutes as i32 + delta)
            .clamp(MIN_MINUTES as i32, MAX_MINUTES as i32) as u32;
        if next != self.selected_minutes {
            self.selected_minutes = next;
            self.total = Duration::from_secs(u64::from(next) * 60);
            self.state = TimerState::Idle;
        }
    }

    pub fn toggle_mode(&mut self) {
        match self.mode {
            TimerMode::Countdown => {
                self.mode = TimerMode::Pomodoro {
                    work_min: 25,
                    short_break_min: 5,
                    long_break_min: 15,
                    cycle: 1,
                };
                self.phase = PomodoroPhase::Work;
                self.set_preset(25);
            }
            TimerMode::Pomodoro { .. } => {
                self.mode = TimerMode::Countdown;
                self.phase = PomodoroPhase::Work;
                self.set_preset(self.selected_minutes);
            }
        }
    }

    pub fn start_or_pause(&mut self, now: Instant) {
        match self.state {
            TimerState::Idle => {
                self.state = TimerState::Running {
                    started_at: now,
                    initial_remaining: self.total,
                };
            }
            TimerState::Running { .. } => {
                let remaining = self.remaining(now);
                if remaining.is_zero() {
                    self.state = TimerState::Finished;
                } else {
                    self.state = TimerState::Paused { remaining };
                }
            }
            TimerState::Paused { remaining } => {
                self.state = TimerState::Running {
                    started_at: now,
                    initial_remaining: remaining,
                };
            }
            TimerState::PendingAction { .. } => {
                self.cancel_pending_action();
            }
            TimerState::Finished => {
                self.acknowledge_finished();
                self.state = TimerState::Running {
                    started_at: now,
                    initial_remaining: self.total,
                };
            }
        }
    }

    pub fn add_minutes(&mut self, minutes: u32, now: Instant) {
        let extra = Duration::from_secs(u64::from(minutes) * 60);
        let cap = Duration::from_secs(u64::from(MAX_MINUTES) * 60);
        match self.state {
            TimerState::Idle => {
                let next = (self.selected_minutes + minutes).min(MAX_MINUTES);
                self.set_preset(next);
            }
            TimerState::Running { .. } => {
                let rem = (self.remaining(now) + extra).min(cap);
                self.total = (self.total + extra).min(cap).max(rem);
                self.state = TimerState::Running {
                    started_at: now,
                    initial_remaining: rem,
                };
            }
            TimerState::Paused { remaining } => {
                let rem = (remaining + extra).min(cap);
                self.total = (self.total + extra).min(cap).max(rem);
                self.state = TimerState::Paused { remaining: rem };
            }
            TimerState::PendingAction { .. } | TimerState::Finished => {
                self.snooze(minutes, now);
            }
        }
    }

    pub fn snooze(&mut self, minutes: u32, now: Instant) {
        let dur = Duration::from_secs(u64::from(minutes.clamp(1, MAX_MINUTES)) * 60);
        self.total = dur;
        self.state = TimerState::Running {
            started_at: now,
            initial_remaining: dur,
        };
    }

    pub fn reset(&mut self) {
        self.state = TimerState::Idle;
        self.total = Duration::from_secs(u64::from(self.selected_minutes) * 60);
    }

    /// Acknowledges a `Finished` timer. In Pomodoro mode, advances cleanly to the
    /// next phase (`Work -> ShortBreak/LongBreak -> Work`).
    pub fn acknowledge_finished(&mut self) {
        match self.mode {
            TimerMode::Countdown => {
                self.reset();
            }
            TimerMode::Pomodoro {
                work_min,
                short_break_min,
                long_break_min,
                cycle,
            } => match self.phase {
                PomodoroPhase::Work => {
                    if cycle >= 4 {
                        self.phase = PomodoroPhase::LongBreak;
                        self.set_preset(long_break_min);
                    } else {
                        self.phase = PomodoroPhase::ShortBreak;
                        self.set_preset(short_break_min);
                    }
                }
                PomodoroPhase::ShortBreak => {
                    self.mode = TimerMode::Pomodoro {
                        work_min,
                        short_break_min,
                        long_break_min,
                        cycle: cycle + 1,
                    };
                    self.phase = PomodoroPhase::Work;
                    self.set_preset(work_min);
                }
                PomodoroPhase::LongBreak => {
                    self.mode = TimerMode::Pomodoro {
                        work_min,
                        short_break_min,
                        long_break_min,
                        cycle: 1,
                    };
                    self.phase = PomodoroPhase::Work;
                    self.set_preset(work_min);
                }
            },
        }
    }

    /// Evaluates the timer at `now` and returns any action transition that occurred.
    pub fn tick(&mut self, now: Instant) -> TimerEvent {
        match self.state {
            TimerState::Running { .. } if self.remaining(now).is_zero() => {
                if self.on_finish.requires_grace_countdown() {
                    self.state = TimerState::PendingAction {
                        action: self.on_finish,
                        started_at: now,
                        grace: Duration::from_secs(POWER_GRACE_SECS),
                    };
                    TimerEvent::GraceStarted(self.on_finish)
                } else {
                    self.state = TimerState::Finished;
                    TimerEvent::Execute(self.on_finish)
                }
            }
            TimerState::PendingAction { action, .. } if self.remaining(now).is_zero() => {
                self.state = TimerState::Finished;
                TimerEvent::Execute(action)
            }
            _ => TimerEvent::None,
        }
    }

    pub fn phase_title(&self) -> String {
        match self.mode {
            TimerMode::Countdown => "Focus Timer".to_owned(),
            TimerMode::Pomodoro { cycle, .. } => match self.phase {
                PomodoroPhase::Work => format!("Pomodoro · Focus #{cycle}"),
                PomodoroPhase::ShortBreak => "Pomodoro · Short Break".to_owned(),
                PomodoroPhase::LongBreak => "Pomodoro · Long Break".to_owned(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_and_resume_never_drifts_remaining_time() {
        let t0 = Instant::now();
        let mut timer = FocusTimer::new();
        timer.set_preset(10);
        timer.start_or_pause(t0);

        let t1 = t0 + Duration::from_secs(40);
        assert_eq!(timer.remaining(t1), Duration::from_secs(560));

        timer.start_or_pause(t1);
        let t2 = t1 + Duration::from_secs(300);
        assert_eq!(timer.remaining(t2), Duration::from_secs(560));

        timer.start_or_pause(t2);
        let t3 = t2 + Duration::from_secs(60);
        assert_eq!(timer.remaining(t3), Duration::from_secs(500));
        assert_eq!(timer.format_mm_ss(t3), "08:20");
    }

    #[test]
    fn tick_transitions_to_finished_once_and_snooze_restarts() {
        let t0 = Instant::now();
        let mut timer = FocusTimer::new();
        timer.set_preset(1);
        timer.start_or_pause(t0);

        assert_eq!(timer.tick(t0 + Duration::from_secs(59)), TimerEvent::None);
        assert_eq!(
            timer.tick(t0 + Duration::from_secs(60)),
            TimerEvent::Execute(TimerAction::Notify)
        );
        assert!(timer.is_finished());
        assert_eq!(timer.tick(t0 + Duration::from_secs(61)), TimerEvent::None);

        let t_snooze = t0 + Duration::from_secs(65);
        timer.snooze(5, t_snooze);
        assert!(timer.is_running());
        assert_eq!(timer.remaining(t_snooze), Duration::from_secs(300));
    }

    #[test]
    fn power_action_runs_10s_grace_countdown_and_can_be_canceled() {
        let t0 = Instant::now();
        let mut timer = FocusTimer::new();
        timer.on_finish = TimerAction::Sleep;
        timer.set_preset(1);
        timer.start_or_pause(t0);

        let t_end = t0 + Duration::from_secs(60);
        assert_eq!(
            timer.tick(t_end),
            TimerEvent::GraceStarted(TimerAction::Sleep)
        );
        assert_eq!(
            timer.pending_action(t_end + Duration::from_secs(4)),
            Some((TimerAction::Sleep, 6))
        );

        // Canceling before 10s prevents execution.
        timer.cancel_pending_action();
        assert!(!timer.is_running());
        assert_eq!(
            timer.tick(t_end + Duration::from_secs(20)),
            TimerEvent::None
        );

        // Letting the full 10s elapse triggers Execute(Sleep).
        timer.start_or_pause(t0);
        assert_eq!(
            timer.tick(t_end),
            TimerEvent::GraceStarted(TimerAction::Sleep)
        );
        assert_eq!(
            timer.tick(t_end + Duration::from_secs(POWER_GRACE_SECS)),
            TimerEvent::Execute(TimerAction::Sleep)
        );
    }

    #[test]
    fn pomodoro_cycles_through_short_and_long_breaks() {
        let mut timer = FocusTimer::new();
        timer.toggle_mode();
        assert!(matches!(timer.mode, TimerMode::Pomodoro { cycle: 1, .. }));
        assert_eq!(timer.phase, PomodoroPhase::Work);

        for expected_next in 2..=4 {
            timer.acknowledge_finished();
            assert_eq!(timer.phase, PomodoroPhase::ShortBreak);
            assert_eq!(timer.selected_minutes, 5);

            timer.acknowledge_finished();
            assert_eq!(timer.phase, PomodoroPhase::Work);
            assert_eq!(timer.selected_minutes, 25);
            assert!(matches!(
                timer.mode,
                TimerMode::Pomodoro { cycle, .. } if cycle == expected_next
            ));
        }

        timer.acknowledge_finished();
        assert_eq!(timer.phase, PomodoroPhase::LongBreak);
        assert_eq!(timer.selected_minutes, 15);

        timer.acknowledge_finished();
        assert_eq!(timer.phase, PomodoroPhase::Work);
        assert!(matches!(timer.mode, TimerMode::Pomodoro { cycle: 1, .. }));
    }
}
