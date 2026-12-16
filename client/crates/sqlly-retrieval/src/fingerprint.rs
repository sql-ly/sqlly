use std::io;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::Result;

const HEX: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut hexadecimal = String::with_capacity(bytes.len() * 2);
    push_hex(&mut hexadecimal, bytes);
    hexadecimal
}

fn push_hex(out: &mut String, bytes: &[u8]) {
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
}

struct Sha256Writer(Sha256);

impl io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn sha256_json<T: Serialize>(value: &T) -> Result<String> {
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, value)?;
    let digest = writer.0.finalize();
    let mut hexadecimal = String::with_capacity(7 + digest.len() * 2);
    hexadecimal.push_str("sha256:");
    push_hex(&mut hexadecimal, &digest);
    Ok(hexadecimal)
}
