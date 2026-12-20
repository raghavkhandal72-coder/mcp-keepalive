#![no_main]
use libfuzzer_sys::fuzz_target;
#[path = "../../src/jsonrpc.rs"]
mod jsonrpc;
fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        if let Ok(v) = jsonrpc::parse_line(s) {
            let _ = jsonrpc::method(&v);
            let _ = jsonrpc::id_key(&v);
            let _ = jsonrpc::to_line(&v);
        }
    }
});
