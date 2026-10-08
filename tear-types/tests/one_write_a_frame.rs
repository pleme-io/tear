#![cfg(feature = "bench-probes")]

use std::io::{self, Write};

use tear_types::probes::{Fault, arm};
use tear_types::wire::{Response, encode, write_frame, write_msg};

#[derive(Default)]
struct Calls {
    bytes: Vec<u8>,
    writes: Vec<usize>,
}

impl Write for Calls {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        self.writes.push(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_two_write_fault_restores_a_length_write_then_a_body_write_and_the_same_bytes() {
    let msg = Response::PaneBytes(vec![9; 4_096]);
    let body = encode(&msg).unwrap();
    let mut one = Calls::default();
    write_msg(&mut one, &msg).unwrap();
    arm(&[Fault::TwoWriteFraming]);
    let mut two = Calls::default();
    write_msg(&mut two, &msg).unwrap();
    let mut framed = Calls::default();
    write_frame(&mut framed, &body).unwrap();
    arm(&[]);
    assert_eq!(one.writes, vec![body.len() + 4]);
    assert_eq!(two.writes, vec![4, body.len()]);
    assert_eq!(framed.writes, vec![4, body.len()]);
    assert_eq!(one.bytes, two.bytes);
    assert_eq!(one.bytes, framed.bytes);
}
