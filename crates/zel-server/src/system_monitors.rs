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

//! Per-command host monitors: Bazel's `SystemThermalModule`, `SystemCPUSpeedModule`,
//! `SystemSuspensionModule`, `SystemDiskSpaceModule` and `SystemMemoryPressureModule`.
//!
//! Events from `zel_ffi_bridge::monitors` are logged to the server log (Bazel's `java.log`) and
//! counted while a command is running. Counting starts in [`SystemMonitors::before_command`]
//! and stops in [`SystemMonitors::after_command`], which returns the command's [`CommandStats`].

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use zel_ffi_bridge::monitors::{self, DiskSpaceLevel, SuspensionReason, SystemEvent};
use zel_ffi_bridge::native::system::MemoryPressure;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThermalStats {
    pub event_count: i32,
    pub highest_load: i32,
    pub lowest_load: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuSpeedStats {
    pub event_count: i32,
    pub highest_speed: i32,
    pub lowest_speed: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskSpaceStats {
    pub low_count: i32,
    pub very_low_count: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryPressureStats {
    pub normal_count: i32,
    pub warning_count: i32,
    pub critical_count: i32,
}

/// Everything the monitors saw during one command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandStats {
    pub thermal: ThermalStats,
    pub cpu_speed: CpuSpeedStats,
    pub suspension_event_count: i32,
    pub disk_space: DiskSpaceStats,
    pub memory_pressure: MemoryPressureStats,
}

impl Default for CommandStats {
    fn default() -> Self {
        Self {
            thermal: ThermalStats {
                event_count: 0,
                highest_load: i32::MIN,
                lowest_load: i32::MAX,
            },
            cpu_speed: CpuSpeedStats {
                event_count: 0,
                highest_speed: i32::MIN,
                lowest_speed: i32::MAX,
            },
            suspension_event_count: 0,
            disk_space: DiskSpaceStats::default(),
            memory_pressure: MemoryPressureStats::default(),
        }
    }
}

#[derive(Default)]
struct State {
    monitoring_active: bool,
    stats: CommandStats,
    log_dir: Option<PathBuf>,
}

type LogSink = Box<dyn Fn(&str) + Send + Sync>;

/// Shared by every command of the server process.
pub struct SystemMonitors {
    state: Mutex<State>,
    log: Mutex<Option<LogSink>>,
}

fn thermal_description(value: i32) -> &'static str {
    match value {
        0 => "Nominal",
        33 => "Moderate",
        50 => "Heavy",
        90 => "Trapping",
        100 => "Sleeping",
        _ => "Unknown",
    }
}

fn memory_pressure_name(level: MemoryPressure) -> &'static str {
    match level {
        MemoryPressure::Normal => "Normal",
        MemoryPressure::Warning => "Warning",
        MemoryPressure::Critical => "Critical",
    }
}

impl SystemMonitors {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            log: Mutex::new(None),
        }
    }

    /// The process-wide instance. The first call also starts the OS monitors (macOS only).
    pub fn global() -> &'static Arc<SystemMonitors> {
        static GLOBAL: OnceLock<Arc<SystemMonitors>> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            let monitors = Arc::new(SystemMonitors::new());
            let sink = monitors.clone();
            monitors::register(Box::new(move |event| sink.handle_event(event)));
            monitors
        })
    }

    /// Routes event log lines to `sink` (the server log).
    pub fn set_log_sink(&self, sink: LogSink) {
        *self.log.lock().unwrap() = Some(sink);
    }

    fn log(&self, line: String) {
        if let Some(sink) = self.log.lock().unwrap().as_ref() {
            sink(&line);
        }
    }

    /// Resets the counters and seeds them with the current thermal and CPU speed readings.
    pub fn before_command(&self, initial_thermal: Option<i32>, initial_cpu_speed: Option<i32>) {
        {
            let mut state = self.state.lock().unwrap();
            state.stats = CommandStats::default();
            state.monitoring_active = true;
        }
        if let Some(load) = initial_thermal {
            self.report_thermal(true, load);
        }
        // Bazel only reports a starting CPU speed when it is already throttled.
        if let Some(speed) = initial_cpu_speed.filter(|speed| *speed < 100) {
            self.report_cpu_speed(speed);
        }
    }

    /// Stops counting and returns the command's statistics.
    pub fn after_command(&self) -> CommandStats {
        let mut state = self.state.lock().unwrap();
        state.monitoring_active = false;
        state.stats
    }

    pub fn handle_event(&self, event: SystemEvent) {
        match event {
            SystemEvent::Thermal(load) => self.report_thermal(false, load),
            SystemEvent::CpuSpeed(speed) => self.report_cpu_speed(speed),
            SystemEvent::Suspension(reason) => self.report_suspension(reason),
            SystemEvent::DiskSpace(level) => self.report_disk_space(level),
            SystemEvent::MemoryPressure(level) => self.report_memory_pressure(level),
        }
    }

    fn report_thermal(&self, is_initial: bool, value: i32) {
        let line = format!(
            "SystemThermalEvent: {value} ({})",
            thermal_description(value)
        );
        if !(0..=100).contains(&value) {
            self.log(format!("E {line}"));
        } else if value > 50 {
            self.log(format!("W {line}"));
        } else if !is_initial || value != 0 {
            self.log(format!("I {line}"));
        }
        let mut state = self.state.lock().unwrap();
        if state.monitoring_active {
            let t = &mut state.stats.thermal;
            if t.highest_load >= t.lowest_load || value != 0 {
                t.event_count += 1;
            }
            t.highest_load = t.highest_load.max(value);
            t.lowest_load = t.lowest_load.min(value);
        }
    }

    fn report_cpu_speed(&self, speed: i32) {
        if !(1..=100).contains(&speed) {
            return;
        }
        self.log(format!("I SystemCPUSpeedEvent: {speed}"));
        let mut state = self.state.lock().unwrap();
        if state.monitoring_active {
            let c = &mut state.stats.cpu_speed;
            if c.highest_speed >= c.lowest_speed || speed < 100 {
                c.event_count += 1;
            }
            c.highest_speed = c.highest_speed.max(speed);
            c.lowest_speed = c.lowest_speed.min(speed);
        }
    }

    fn report_suspension(&self, reason: SuspensionReason) {
        self.log(format!("I SystemSuspensionEvent: {}", reason.log_string()));
        let mut state = self.state.lock().unwrap();
        if state.monitoring_active {
            state.stats.suspension_event_count += 1;
        }
    }

    fn report_disk_space(&self, level: DiskSpaceLevel) {
        self.log(format!("I SystemDiskSpaceEvent: {}", level.log_string()));
        let mut state = self.state.lock().unwrap();
        if state.monitoring_active {
            match level {
                DiskSpaceLevel::Low => state.stats.disk_space.low_count += 1,
                DiskSpaceLevel::VeryLow => state.stats.disk_space.very_low_count += 1,
            }
        }
    }

    fn report_memory_pressure(&self, level: MemoryPressure) {
        self.log(format!(
            "I SystemMemoryPressureEvent: {}",
            memory_pressure_name(level)
        ));
        let mut state = self.state.lock().unwrap();
        if state.monitoring_active {
            let m = &mut state.stats.memory_pressure;
            match level {
                MemoryPressure::Normal => m.normal_count += 1,
                MemoryPressure::Warning => m.warning_count += 1,
                MemoryPressure::Critical => m.critical_count += 1,
            }
        }
    }
}

impl Default for SystemMonitors {
    fn default() -> Self {
        Self::new()
    }
}

/// Starts monitoring for one command and ends it (logging a summary) on drop.
pub struct CommandMonitoring {
    monitors: Arc<SystemMonitors>,
}

impl CommandMonitoring {
    pub fn start(monitors: &Arc<SystemMonitors>) -> Self {
        monitors.before_command(monitors::thermal_load(), monitors::cpu_speed_percent());
        Self {
            monitors: monitors.clone(),
        }
    }
}

impl Drop for CommandMonitoring {
    fn drop(&mut self) {
        let stats = self.monitors.after_command();
        let defaults = CommandStats::default();
        if stats != defaults {
            self.monitors.log(format!(
                "I System monitors: thermal events={} suspensions={} cpu speed events={} \
                 disk low={} very low={} memory pressure warning={} critical={}",
                stats.thermal.event_count,
                stats.suspension_event_count,
                stats.cpu_speed.event_count,
                stats.disk_space.low_count,
                stats.disk_space.very_low_count,
                stats.memory_pressure.warning_count,
                stats.memory_pressure.critical_count,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitors() -> (SystemMonitors, Arc<Mutex<Vec<String>>>) {
        let m = SystemMonitors::new();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        m.set_log_sink(Box::new(move |l| sink.lock().unwrap().push(l.to_string())));
        (m, lines)
    }

    #[test]
    fn thermal_counts_match_bazel_semantics() {
        let (m, lines) = monitors();
        m.before_command(Some(0), None);
        // Nominal initial reading is neither logged nor counted.
        assert!(lines.lock().unwrap().is_empty());
        m.handle_event(SystemEvent::Thermal(50));
        m.handle_event(SystemEvent::Thermal(90));
        m.handle_event(SystemEvent::Thermal(0));
        let stats = m.after_command();
        assert_eq!(stats.thermal.event_count, 3);
        assert_eq!(stats.thermal.highest_load, 90);
        assert_eq!(stats.thermal.lowest_load, 0);
        let lines = lines.lock().unwrap();
        assert_eq!(lines[0], "I SystemThermalEvent: 50 (Heavy)");
        assert_eq!(lines[1], "W SystemThermalEvent: 90 (Trapping)");
        assert_eq!(lines[2], "I SystemThermalEvent: 0 (Nominal)");
    }

    #[test]
    fn events_outside_a_command_are_logged_but_not_counted() {
        let (m, lines) = monitors();
        m.handle_event(SystemEvent::Suspension(SuspensionReason::Sleep));
        m.handle_event(SystemEvent::DiskSpace(DiskSpaceLevel::Low));
        assert_eq!(lines.lock().unwrap().len(), 2);
        m.before_command(None, None);
        assert_eq!(m.after_command(), CommandStats::default());
    }

    #[test]
    fn suspension_disk_memory_and_cpu_are_counted_per_command() {
        let (m, lines) = monitors();
        m.before_command(None, Some(60));
        m.handle_event(SystemEvent::Suspension(SuspensionReason::Sleep));
        m.handle_event(SystemEvent::Suspension(SuspensionReason::Wake));
        m.handle_event(SystemEvent::DiskSpace(DiskSpaceLevel::VeryLow));
        m.handle_event(SystemEvent::MemoryPressure(MemoryPressure::Critical));
        m.handle_event(SystemEvent::CpuSpeed(100));
        m.handle_event(SystemEvent::CpuSpeed(0)); // out of range, ignored
        let stats = m.after_command();
        assert_eq!(stats.suspension_event_count, 2);
        assert_eq!(stats.disk_space.very_low_count, 1);
        assert_eq!(stats.memory_pressure.critical_count, 1);
        assert_eq!(stats.cpu_speed.event_count, 2);
        assert_eq!(stats.cpu_speed.lowest_speed, 60);
        assert_eq!(stats.cpu_speed.highest_speed, 100);
        assert!(lines
            .lock()
            .unwrap()
            .contains(&"I SystemSuspensionEvent: Computer woken up".to_string()));

        // A new command starts from scratch.
        m.before_command(None, None);
        assert_eq!(m.after_command(), CommandStats::default());
    }
}
