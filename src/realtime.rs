use std::marker::PhantomData;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::System::Threading::{
    AVRT_PRIORITY_HIGH, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority, GetCurrentThread, GetThreadPriority, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST,
};
use windows_sys::core::PCWSTR;
use windows_sys::w;

const THREAD_PRIORITY_ERROR_RETURN: i32 = i32::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulingMode {
    Mmcss { priority_boosted: bool },
    ThreadPriority,
    Unchanged,
}

enum PriorityState {
    Mmcss {
        handle: HANDLE,
        priority_boosted: bool,
    },
    ThreadPriority {
        previous: Option<i32>,
    },
    Unchanged,
}

/// Thread-scoped Windows real-time audio scheduling guard.
///
/// Registers the current thread with MMCSS ("Pro Audio" + `AVRT_PRIORITY_HIGH`)
/// and falls back to `SetThreadPriority(THREAD_PRIORITY_HIGHEST)` if MMCSS is
/// unavailable. Restores thread scheduling state on `Drop` on the same thread.
pub struct RealtimeAudioGuard {
    state: PriorityState,
    // MMCSS and GetCurrentThread() priority changes must be reverted on the owning thread.
    _not_send: PhantomData<*const ()>,
}

impl RealtimeAudioGuard {
    pub fn pro_audio() -> Self {
        Self::enter_task(w!("Pro Audio"))
    }

    fn enter_task(task_name: PCWSTR) -> Self {
        let mut task_index = 0_u32;
        // SAFETY: `task_name` is a valid NUL-terminated UTF-16 string and `task_index` is valid.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(task_name, &mut task_index) };
        if !handle.is_null() {
            // SAFETY: `handle` was returned by a successful `AvSetMmThreadCharacteristicsW` call.
            let priority_boosted =
                unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) } != 0;
            return Self {
                state: PriorityState::Mmcss {
                    handle,
                    priority_boosted,
                },
                _not_send: PhantomData,
            };
        }
        Self::enter_thread_priority_fallback()
    }

    fn enter_thread_priority_fallback() -> Self {
        // SAFETY: `GetCurrentThread` returns a valid pseudo-handle for the calling thread.
        let thread = unsafe { GetCurrentThread() };
        let previous = unsafe { GetThreadPriority(thread) };
        let previous = (previous != THREAD_PRIORITY_ERROR_RETURN).then_some(previous);
        if unsafe { SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST) } != 0 {
            Self {
                state: PriorityState::ThreadPriority { previous },
                _not_send: PhantomData,
            }
        } else {
            Self {
                state: PriorityState::Unchanged,
                _not_send: PhantomData,
            }
        }
    }

    pub fn mode(&self) -> SchedulingMode {
        match self.state {
            PriorityState::Mmcss {
                priority_boosted, ..
            } => SchedulingMode::Mmcss { priority_boosted },
            PriorityState::ThreadPriority { .. } => SchedulingMode::ThreadPriority,
            PriorityState::Unchanged => SchedulingMode::Unchanged,
        }
    }

    pub fn mode_label(&self) -> &'static str {
        match self.mode() {
            SchedulingMode::Mmcss {
                priority_boosted: true,
            } => "mmcss-pro-audio-high",
            SchedulingMode::Mmcss {
                priority_boosted: false,
            } => "mmcss-pro-audio",
            SchedulingMode::ThreadPriority => "thread-priority-highest",
            SchedulingMode::Unchanged => "default",
        }
    }
}

impl Drop for RealtimeAudioGuard {
    fn drop(&mut self) {
        match self.state {
            PriorityState::Mmcss { handle, .. } => {
                // SAFETY: `handle` was acquired on this thread and `RealtimeAudioGuard` is `!Send`.
                unsafe {
                    AvRevertMmThreadCharacteristics(handle);
                }
            }
            PriorityState::ThreadPriority {
                previous: Some(previous),
            } => {
                // SAFETY: Restores the calling thread's prior Win32 priority on the same thread.
                unsafe {
                    SetThreadPriority(GetCurrentThread(), previous);
                }
            }
            PriorityState::ThreadPriority { previous: None } | PriorityState::Unchanged => {}
        }
    }
}

/// Process-scoped 1 ms Windows multimedia timer resolution guard.
pub struct TimerResolution(bool);

impl TimerResolution {
    pub fn start() -> Self {
        // SAFETY: A successful `timeBeginPeriod(1)` request is paired with `timeEndPeriod(1)` on `Drop`.
        Self(unsafe { timeBeginPeriod(1) } == 0)
    }

    pub fn active(&self) -> bool {
        self.0
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Matches the successful `timeBeginPeriod(1)` call in `start`.
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmcss_pro_audio_and_timer_guards_acquire_and_revert_cleanly() {
        std::thread::spawn(|| {
            let initial_priority = unsafe { GetThreadPriority(GetCurrentThread()) };
            {
                let timer = TimerResolution::start();
                assert!(
                    timer.active(),
                    "timeBeginPeriod(1) should succeed on Windows"
                );

                let guard = RealtimeAudioGuard::pro_audio();
                assert!(
                    matches!(
                        guard.mode(),
                        SchedulingMode::Mmcss { .. } | SchedulingMode::ThreadPriority
                    ),
                    "expected MMCSS or thread priority boost, got {:?}",
                    guard.mode()
                );
                assert_ne!(guard.mode_label(), "default");
            }
            let restored_priority = unsafe { GetThreadPriority(GetCurrentThread()) };
            assert_eq!(
                restored_priority, initial_priority,
                "thread priority should be restored after guard drops"
            );
        })
        .join()
        .expect("realtime guard thread panicked");
    }

    #[test]
    fn invalid_mmcss_task_falls_back_to_thread_priority_and_restores_on_drop() {
        std::thread::spawn(|| {
            let initial_priority = unsafe { GetThreadPriority(GetCurrentThread()) };
            {
                let guard = RealtimeAudioGuard::enter_task(w!("SoundBridgeNonexistentMmcssTask"));
                assert_eq!(guard.mode(), SchedulingMode::ThreadPriority);
                assert_eq!(guard.mode_label(), "thread-priority-highest");
                let boosted = unsafe { GetThreadPriority(GetCurrentThread()) };
                assert_eq!(boosted, THREAD_PRIORITY_HIGHEST);
            }
            let restored = unsafe { GetThreadPriority(GetCurrentThread()) };
            assert_eq!(restored, initial_priority);
        })
        .join()
        .expect("fallback priority thread panicked");
    }
}
