//! Sends each argument as one JSON IPC line to mpv's socket and prints the
//! replies. `--overlay <path>` first writes a 400x120 half-transparent red
//! BGRA bitmap there, for an `overlay-add` test.
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    let socket = args.next().expect("usage: ipc-probe <socket> [--overlay <path>] <json>...");
    if args.peek().map(String::as_str) == Some("--overlay") {
        args.next();
        let path = args.next().expect("--overlay needs a path");
        let px: Vec<u8> = [0u8, 0, 200, 160].repeat(400 * 120);
        std::fs::write(&path, px).expect("write overlay");
    }
    let mut stream = UnixStream::connect(&socket).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    for (i, cmd) in args.enumerate() {
        let line = cmd.replacen('{', &format!("{{\"request_id\":{},", i + 1), 1);
        stream.write_all(line.as_bytes()).unwrap();
        stream.write_all(b"\n").unwrap();
        println!("> {line}");
        // Skip events until the reply with our request id.
        loop {
            let mut reply = String::new();
            if reader.read_line(&mut reply).unwrap_or(0) == 0 {
                println!("< (no reply)");
                break;
            }
            if reply.contains(&format!("\"request_id\":{}", i + 1)) {
                print!("< {reply}");
                break;
            }
        }
    }
}
