//! Prints `system::net_io_counters()` as `name rx_bytes tx_bytes` for comparison with `netstat -ib`.
#[cfg(unix)]
fn main() {
    for (name, rx, tx) in zel_sys::native::system::net_io_counters() {
        println!("{name} {rx} {tx}");
    }
}

#[cfg(not(unix))]
fn main() {}
