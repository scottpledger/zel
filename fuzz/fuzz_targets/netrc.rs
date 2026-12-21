#![no_main]

use libfuzzer_sys::fuzz_target;
use zel_bzlmod::netrc::Netrc;

fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        if let Ok(n) = Netrc::parse(s) {
            let _ = n.get_credential("example.com");
        }
    }
});
