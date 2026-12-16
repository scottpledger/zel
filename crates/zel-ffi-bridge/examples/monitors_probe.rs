//! Manual probe for the host event monitors. Run it, then post test notifications, e.g.
//! `notifyutil -s com.google.bazel.test.thermalpressurelevel 2 -p com.google.bazel.test.thermalpressurelevel`
//! or send the process `SIGTSTP`/`SIGCONT`. Exits after the number of seconds given as argv[1].
use std::time::Duration;
use zel_ffi_bridge::monitors;

fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(30);
    println!("pid={}", std::process::id());
    println!("thermal_load={:?}", monitors::thermal_load());
    println!("cpu_speed_percent={:?}", monitors::cpu_speed_percent());
    let started = monitors::register(Box::new(|event| println!("event: {event:?}")));
    println!("register={started}");
    std::thread::sleep(Duration::from_secs(secs));
}
