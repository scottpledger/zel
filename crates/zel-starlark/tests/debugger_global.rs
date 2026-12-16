//! A globally installed debug server attaches a debugger to every new `EvalContext`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use zel_starlark::debug::{global_port, install_global, DebugServer};
use zel_starlark::EvalContext;

#[test]
fn global_server_attaches_to_new_contexts() {
    assert!(EvalContext::default().debugger.is_none());
    let server = Arc::new(DebugServer::bind(0).unwrap());
    let port = server.port();
    let client = std::thread::spawn(move || {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // DebugRequest { sequence_number: 1, start_debugging (105): {} }
        let msg = [0x08, 0x01, 0xca, 0x06, 0x00];
        s.write_all(&[msg.len() as u8]).unwrap();
        s.write_all(&msg).unwrap();
        let mut len = [0u8];
        s.read_exact(&mut len).unwrap();
        let mut buf = vec![0u8; len[0] as usize];
        s.read_exact(&mut buf).unwrap();
    });
    server.wait_for_client().unwrap();
    assert!(install_global(server.clone()));
    assert!(!install_global(server));
    assert_eq!(global_port(), Some(port));
    let mut ctx = EvalContext::default();
    assert!(ctx.debugger.is_some());
    ctx.eval_str("x = 1\n").unwrap();
    client.join().unwrap();
}
