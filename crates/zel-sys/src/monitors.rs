// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Host event monitors: Rust equivalents of Bazel's
//! `src/main/native/darwin/system_{thermal,cpu_speed,suspension,disk_space,memory_pressure}_*`.
//!
//! On macOS [`register`] starts one background thread that watches the same OS notification
//! sources as Bazel (libSystem `notify` keys, IOKit power messages, `SIGTSTP`/`SIGCONT` through
//! kqueue and the kernel memory-pressure sysctl) and forwards each change as a [`SystemEvent`].
//! On other platforms the monitors do not exist and [`register`] reports that.
//!
//! The notify keys `com.google.bazel.test.*` match the ones Bazel's own monitors register, so
//! `notifyutil -s com.google.bazel.test.thermalpressurelevel 50 -p com.google.bazel.test.thermalpressurelevel`
//! drives the thermal path without needing a hot machine.

use crate::native::system::MemoryPressure;

/// Why the system (or the server process) was suspended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspensionReason {
    Sigtstp = 0,
    Sigcont = 1,
    Sleep = 2,
    Wake = 3,
}

impl SuspensionReason {
    pub fn log_string(self) -> &'static str {
        match self {
            Self::Sigtstp => "Signal SIGTSTP",
            Self::Sigcont => "Signal SIGCONT",
            Self::Sleep => "Computer put to sleep",
            Self::Wake => "Computer woken up",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskSpaceLevel {
    Low = 0,
    VeryLow = 1,
}

impl DiskSpaceLevel {
    pub fn log_string(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::VeryLow => "Very Low",
        }
    }
}

/// One change reported by an OS monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEvent {
    /// Thermal pressure as Bazel's 0/33/50/90/100 load scale.
    Thermal(i32),
    /// CPU speed limit as a percentage in `1..=100`.
    CpuSpeed(i32),
    Suspension(SuspensionReason),
    DiskSpace(DiskSpaceLevel),
    MemoryPressure(MemoryPressure),
}

/// Maps `OSThermalPressureLevel` (0..=4) to Bazel's thermal load scale.
pub fn thermal_load_from_level(level: u64) -> Option<i32> {
    Some(match level {
        0 => 0,
        1 => 33,
        2 => 50,
        3 => 90,
        4 => 100,
        _ => return None,
    })
}

/// Current thermal load (`0..=100`), or `None` where the OS does not report it.
pub fn thermal_load() -> Option<i32> {
    imp::thermal_load()
}

/// Current CPU speed limit in percent (`100` = unthrottled), or `None` when unavailable.
pub fn cpu_speed_percent() -> Option<i32> {
    imp::cpu_speed_percent()
}

/// Starts the platform monitors (once per process) and calls `callback` from the monitor thread
/// for every event. Returns `false` when this platform has no monitors or they were already
/// started.
pub fn register(callback: Box<dyn Fn(SystemEvent) + Send + Sync + 'static>) -> bool {
    imp::register(callback)
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    pub fn thermal_load() -> Option<i32> {
        None
    }
    pub fn cpu_speed_percent() -> Option<i32> {
        None
    }
    pub fn register(_callback: Box<dyn Fn(SystemEvent) + Send + Sync + 'static>) -> bool {
        false
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_void};
    use std::sync::OnceLock;
    use std::time::Duration;

    type Callback = Box<dyn Fn(SystemEvent) + Send + Sync + 'static>;
    static CALLBACK: OnceLock<Callback> = OnceLock::new();

    fn emit(event: SystemEvent) {
        if let Some(callback) = CALLBACK.get() {
            callback(event);
        }
    }

    const NOTIFY_STATUS_OK: u32 = 0;
    const THERMAL_KEY: &str = "com.apple.system.thermalpressurelevel";
    const THERMAL_TEST_KEY: &str = "com.google.bazel.test.thermalpressurelevel";
    // `kIOPMCPUPowerNotificationKey` from IOKit/pwr_mgt/IOPMLib.h.
    const CPU_POWER_KEY: &str = "com.apple.system.power.CPU";
    const CPU_SPEED_TEST_KEY: &str = "com.google.bazel.test.cpuspeed";
    // `kNotifyVFSLowDiskSpace` / `kNotifyVFSVeryLowDiskSpace` from sys/mount.h and Bazel.
    const LOW_DISK_KEY: &str = "com.apple.system.lowdiskspace";
    const VERY_LOW_DISK_KEY: &str = "com.apple.system.verylowdiskspace";
    const LOW_DISK_TEST_KEY: &str = "com.google.bazel.test.diskspace.low";
    const VERY_LOW_DISK_TEST_KEY: &str = "com.google.bazel.test.diskspace.verylow";

    extern "C" {
        fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
        fn notify_check(token: c_int, check: *mut c_int) -> u32;
        fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    }

    /// A libSystem notify key polled with `notify_check`.
    struct NotifyKey {
        token: c_int,
    }

    impl NotifyKey {
        fn register(name: &str) -> Option<Self> {
            let name = CString::new(name).ok()?;
            let mut token = 0;
            // SAFETY: `name` is NUL terminated and `token` is a valid out pointer.
            (unsafe { notify_register_check(name.as_ptr(), &mut token) } == NOTIFY_STATUS_OK)
                .then_some(Self { token })
        }

        /// True if the key was posted since the last call (the first call reports the
        /// registration itself, which callers discard through `prime`).
        fn changed(&self) -> bool {
            let mut changed = 0;
            // SAFETY: `changed` is a valid out pointer.
            let status = unsafe { notify_check(self.token, &mut changed) };
            status == NOTIFY_STATUS_OK && changed != 0
        }

        fn state(&self) -> Option<u64> {
            let mut state = 0u64;
            // SAFETY: `state` is a valid out pointer.
            (unsafe { notify_get_state(self.token, &mut state) } == NOTIFY_STATUS_OK)
                .then_some(state)
        }

        fn prime(self) -> Self {
            let _ = self.changed();
            self
        }
    }

    fn thermal_state_of(key: &NotifyKey) -> Option<i32> {
        thermal_load_from_level(key.state()?)
    }

    pub fn thermal_load() -> Option<i32> {
        thermal_state_of(&NotifyKey::register(THERMAL_KEY)?)
    }

    // --- CPU speed (IOPMCopyCPUPowerStatus) ---------------------------------------------------

    type CfTypeRef = *const c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(
            allocator: CfTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CfTypeRef;
        fn CFDictionaryGetValue(dict: CfTypeRef, key: CfTypeRef) -> CfTypeRef;
        fn CFNumberGetValue(number: CfTypeRef, the_type: c_int, value: *mut c_void) -> u8;
        fn CFRelease(value: CfTypeRef);
        fn CFRunLoopGetCurrent() -> CfTypeRef;
        fn CFRunLoopAddSource(run_loop: CfTypeRef, source: CfTypeRef, mode: CfTypeRef);
        fn CFRunLoopRun();
        static kCFRunLoopDefaultMode: CfTypeRef;
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMCopyCPUPowerStatus(status: *mut CfTypeRef) -> c_int;
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            port: *mut CfTypeRef,
            callback: extern "C" fn(*mut c_void, u32, u32, *mut c_void),
            notifier: *mut u32,
        ) -> u32;
        fn IOAllowPowerChange(kernel_port: u32, notification_id: isize) -> c_int;
        fn IONotificationPortGetRunLoopSource(port: CfTypeRef) -> CfTypeRef;
    }

    const CF_NUMBER_INT_TYPE: c_int = 9;
    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    pub fn cpu_speed_percent() -> Option<i32> {
        let mut status: CfTypeRef = std::ptr::null();
        // SAFETY: `status` is a valid out pointer; ownership of the dictionary is ours.
        if unsafe { IOPMCopyCPUPowerStatus(&mut status) } != 0 || status.is_null() {
            return None;
        }
        let key = CString::new("CPU_Speed_Limit").expect("static string has no NUL");
        // SAFETY: valid NUL-terminated key; the dictionary and key are released below.
        let speed = unsafe {
            let cf_key =
                CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), CF_STRING_ENCODING_UTF8);
            let mut speed = None;
            if !cf_key.is_null() {
                let number = CFDictionaryGetValue(status, cf_key);
                if !number.is_null() {
                    let mut value: c_int = 0;
                    if CFNumberGetValue(
                        number,
                        CF_NUMBER_INT_TYPE,
                        (&mut value as *mut c_int).cast(),
                    ) != 0
                    {
                        speed = Some(value);
                    }
                }
                CFRelease(cf_key);
            }
            CFRelease(status);
            speed
        };
        speed.filter(|speed| (1..=100).contains(speed))
    }

    // --- Sleep / wake (IORegisterForSystemPower) ----------------------------------------------

    const IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xE000_0270;
    const IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xE000_0280;
    const IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xE000_0300;
    static POWER_CONNECT_PORT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    extern "C" fn power_callback(
        _refcon: *mut c_void,
        _service: u32,
        message_type: u32,
        message_argument: *mut c_void,
    ) {
        let port = POWER_CONNECT_PORT.load(std::sync::atomic::Ordering::SeqCst);
        match message_type {
            IO_MESSAGE_CAN_SYSTEM_SLEEP => {
                // SAFETY: `port` came from IORegisterForSystemPower and the argument is the
                // notification ID the kernel handed to this callback.
                unsafe { IOAllowPowerChange(port, message_argument as isize) };
            }
            IO_MESSAGE_SYSTEM_WILL_SLEEP => {
                emit(SystemEvent::Suspension(SuspensionReason::Sleep));
                // SAFETY: as above.
                unsafe { IOAllowPowerChange(port, message_argument as isize) };
            }
            IO_MESSAGE_SYSTEM_HAS_POWERED_ON => {
                emit(SystemEvent::Suspension(SuspensionReason::Wake));
            }
            _ => {}
        }
    }

    fn run_power_loop() {
        let mut port: CfTypeRef = std::ptr::null();
        let mut notifier = 0u32;
        // SAFETY: out pointers are valid; `power_callback` has the required C signature.
        let connect = unsafe {
            IORegisterForSystemPower(
                std::ptr::null_mut(),
                &mut port,
                power_callback,
                &mut notifier,
            )
        };
        if connect == 0 || port.is_null() {
            return;
        }
        POWER_CONNECT_PORT.store(connect, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: `port` is a live notification port; the run loop belongs to this thread.
        unsafe {
            let source = IONotificationPortGetRunLoopSource(port);
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
            CFRunLoopRun();
        }
    }

    // --- Main monitor loop (kqueue for signals, notify keys, memory pressure) ------------------

    #[repr(C)]
    struct KEvent {
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: isize,
        udata: *mut c_void,
    }

    #[repr(C)]
    struct TimeSpec {
        sec: i64,
        nsec: i64,
    }

    extern "C" {
        fn kqueue() -> c_int;
        fn kevent(
            kq: c_int,
            changelist: *const KEvent,
            nchanges: c_int,
            eventlist: *mut KEvent,
            nevents: c_int,
            timeout: *const TimeSpec,
        ) -> c_int;
    }

    const EVFILT_SIGNAL: i16 = -6;
    const EV_ADD: u16 = 0x1;
    const SIGTSTP: usize = 18;
    const SIGCONT: usize = 19;
    const POLL_INTERVAL: Duration = Duration::from_millis(250);

    fn signal_kqueue() -> Option<c_int> {
        // SAFETY: plain kqueue(2) calls with valid, fully initialised arguments.
        unsafe {
            let kq = kqueue();
            if kq < 0 {
                return None;
            }
            for signal in [SIGTSTP, SIGCONT] {
                let change = KEvent {
                    ident: signal,
                    filter: EVFILT_SIGNAL,
                    flags: EV_ADD,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                if kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
                    return None;
                }
            }
            Some(kq)
        }
    }

    /// Waits up to `POLL_INTERVAL` for a signal and returns the suspension reasons seen.
    fn wait_signals(kq: c_int) -> Vec<SuspensionReason> {
        let mut events: [KEvent; 4] = std::array::from_fn(|_| KEvent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        });
        let timeout = TimeSpec {
            sec: POLL_INTERVAL.as_secs() as i64,
            nsec: POLL_INTERVAL.subsec_nanos() as i64,
        };
        // SAFETY: `events` has room for the 4 events requested.
        let n = unsafe { kevent(kq, std::ptr::null(), 0, events.as_mut_ptr(), 4, &timeout) };
        events
            .iter()
            .take(n.max(0) as usize)
            .filter_map(|event| match event.ident {
                SIGTSTP => Some(SuspensionReason::Sigtstp),
                SIGCONT => Some(SuspensionReason::Sigcont),
                _ => None,
            })
            .collect()
    }

    fn run_monitor_loop() {
        let thermal = NotifyKey::register(THERMAL_KEY).map(NotifyKey::prime);
        let thermal_test = NotifyKey::register(THERMAL_TEST_KEY).map(NotifyKey::prime);
        let cpu = NotifyKey::register(CPU_POWER_KEY).map(NotifyKey::prime);
        let cpu_test = NotifyKey::register(CPU_SPEED_TEST_KEY).map(NotifyKey::prime);
        let low_disk = NotifyKey::register(LOW_DISK_KEY).map(NotifyKey::prime);
        let very_low_disk = NotifyKey::register(VERY_LOW_DISK_KEY).map(NotifyKey::prime);
        let low_disk_test = NotifyKey::register(LOW_DISK_TEST_KEY).map(NotifyKey::prime);
        let very_low_disk_test = NotifyKey::register(VERY_LOW_DISK_TEST_KEY).map(NotifyKey::prime);
        let kq = signal_kqueue();
        let mut pressure = crate::native::system::memory_pressure();
        loop {
            let reasons = match kq {
                Some(kq) => wait_signals(kq),
                None => {
                    std::thread::sleep(POLL_INTERVAL);
                    Vec::new()
                }
            };
            for reason in reasons {
                emit(SystemEvent::Suspension(reason));
            }
            for key in [&thermal, &thermal_test].into_iter().flatten() {
                if key.changed() {
                    if let Some(load) = thermal_state_of(key) {
                        emit(SystemEvent::Thermal(load));
                    }
                }
            }
            if cpu.as_ref().is_some_and(NotifyKey::changed) {
                if let Some(speed) = cpu_speed_percent() {
                    emit(SystemEvent::CpuSpeed(speed));
                }
            }
            if cpu_test.as_ref().is_some_and(NotifyKey::changed) {
                // The test key carries the speed as its state, like Bazel's.
                if let Some(speed) = cpu_test
                    .as_ref()
                    .and_then(NotifyKey::state)
                    .and_then(|s| i32::try_from(s).ok())
                {
                    emit(SystemEvent::CpuSpeed(speed));
                }
            }
            for key in [&low_disk, &low_disk_test].into_iter().flatten() {
                if key.changed() {
                    emit(SystemEvent::DiskSpace(DiskSpaceLevel::Low));
                }
            }
            for key in [&very_low_disk, &very_low_disk_test].into_iter().flatten() {
                if key.changed() {
                    emit(SystemEvent::DiskSpace(DiskSpaceLevel::VeryLow));
                }
            }
            let now = crate::native::system::memory_pressure();
            if now != pressure {
                pressure = now;
                emit(SystemEvent::MemoryPressure(now));
            }
        }
    }

    pub fn register(callback: Callback) -> bool {
        if CALLBACK.set(callback).is_err() {
            return false;
        }
        let power = std::thread::Builder::new()
            .name("zel-power-monitor".into())
            .spawn(run_power_loop);
        let monitor = std::thread::Builder::new()
            .name("zel-system-monitor".into())
            .spawn(run_monitor_loop);
        power.is_ok() && monitor.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thermal_levels_map_to_bazel_load_scale() {
        let loads: Vec<_> = (0..=4).filter_map(thermal_load_from_level).collect();
        assert_eq!(loads, [0, 33, 50, 90, 100]);
        assert_eq!(thermal_load_from_level(5), None);
    }

    #[test]
    fn log_strings_match_bazel() {
        assert_eq!(
            SuspensionReason::Sleep.log_string(),
            "Computer put to sleep"
        );
        assert_eq!(SuspensionReason::Wake.log_string(), "Computer woken up");
        assert_eq!(DiskSpaceLevel::VeryLow.log_string(), "Very Low");
    }
}
