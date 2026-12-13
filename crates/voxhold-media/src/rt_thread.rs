//! Real-time audio thread priority & EcoQoS protection.
//!
//! Enters Windows MMCSS `"Pro Audio"` (`AVRT_PRIORITY_CRITICAL`) and disables
//! Windows 11 `ThreadPowerThrottling` (EcoQoS) while the guard is alive so heavy
//! background workloads (games, encoders, builds) do not starve capture,
//! playout, or WASAPI loopback threads into audible glitches.

/// RAII guard raising the current thread to real-time audio priority.
pub(crate) struct ProAudioGuard {
    #[cfg(windows)]
    mmcss_handle: isize,
}

impl ProAudioGuard {
    pub(crate) fn enter() -> Self {
        #[cfg(windows)]
        {
            windows::enter()
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

#[cfg(windows)]
impl Drop for ProAudioGuard {
    fn drop(&mut self) {
        if self.mmcss_handle != 0 {
            unsafe {
                windows::AvRevertMmThreadCharacteristics(self.mmcss_handle);
            }
            self.mmcss_handle = 0;
        }
    }
}

#[cfg(windows)]
mod windows {
    use core::ffi::c_void;

    const THREAD_POWER_THROTTLING: i32 = 4;
    const THREAD_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const THREAD_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;
    const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
    const AVRT_PRIORITY_CRITICAL: i32 = 2;

    #[repr(C)]
    struct ThreadPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        fn SetThreadInformation(
            thread: isize,
            information_class: i32,
            information: *const c_void,
            information_size: u32,
        ) -> i32;
    }

    #[link(name = "avrt")]
    unsafe extern "system" {
        fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> isize;
        fn AvSetMmThreadPriority(avrt_handle: isize, priority: i32) -> i32;
        pub(super) fn AvRevertMmThreadCharacteristics(avrt_handle: isize) -> i32;
    }

    // UTF-16 `"Pro Audio\0"`
    const PRO_AUDIO_TASK: [u16; 10] = [
        b'P' as u16,
        b'r' as u16,
        b'o' as u16,
        b' ' as u16,
        b'A' as u16,
        b'u' as u16,
        b'd' as u16,
        b'i' as u16,
        b'o' as u16,
        0,
    ];

    pub(super) fn enter() -> super::ProAudioGuard {
        let thread = unsafe { GetCurrentThread() };
        let throttling = ThreadPowerThrottlingState {
            version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            state_mask: 0,
        };
        unsafe {
            let _ = SetThreadInformation(
                thread,
                THREAD_POWER_THROTTLING,
                &throttling as *const _ as *const c_void,
                core::mem::size_of::<ThreadPowerThrottlingState>() as u32,
            );
        }

        let mut task_index = 0_u32;
        let mmcss_handle =
            unsafe { AvSetMmThreadCharacteristicsW(PRO_AUDIO_TASK.as_ptr(), &mut task_index) };
        if mmcss_handle != 0 {
            unsafe {
                let _ = AvSetMmThreadPriority(mmcss_handle, AVRT_PRIORITY_CRITICAL);
            }
        } else {
            unsafe {
                let _ = SetThreadPriority(thread, THREAD_PRIORITY_TIME_CRITICAL);
            }
        }
        super::ProAudioGuard { mmcss_handle }
    }
}

#[cfg(test)]
mod tests {
    use super::ProAudioGuard;

    #[test]
    fn pro_audio_guard_enters_and_drops_cleanly() {
        let guard = ProAudioGuard::enter();
        drop(guard);
    }
}
