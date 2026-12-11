#![no_std]

//! ADB wire protocol codec.
//!
//! Wire layout comes from AOSP `system/core/adb/adb.h`:
//!
//! ```text
//! struct amessage {
//!     unsigned command;      // command identifier constant
//!     unsigned arg0;         // first argument
//!     unsigned arg1;         // second argument
//!     unsigned data_length;  // length of payload (0 is allowed)
//!     unsigned data_check;   // checksum of data payload
//!     unsigned magic;        // command ^ 0xffffffff
//! };
//! ```
//!
//! All u32 fields are little-endian. Payload follows the 24-byte header.

// ---------------------------------------------------------------------------
// Constants (verified against android.googlesource.com platform/system/core adb/adb.h)
// ---------------------------------------------------------------------------

pub const A_SYNC: u32 = 0x434e_5953;
pub const A_CNXN: u32 = 0x4e58_4e43;
pub const A_AUTH: u32 = 0x4854_5541;
pub const A_OPEN: u32 = 0x4e45_504f;
pub const A_OKAY: u32 = 0x5941_4b4f;
pub const A_CLSE: u32 = 0x4553_4c43;
pub const A_WRTE: u32 = 0x4554_5257;
pub const A_STLS: u32 = 0x534c_5453;

/// ADB protocol version.
/// 0x01000000 = 带 checksum；0x01000001 = skip checksum（AOSP 2017 起默认）。
/// 对齐 PC adb / Go libadb 用 0x01000001，让 adbd 走 skip-checksum 分支，
/// 少一个可能出错的环节。
pub const A_VERSION: u32 = 0x0100_0001;
/// CNXN 里声明的 max payload。PC adb 与 Go libadb 都发 1MB，
/// 本固件实际收发远小于此值，声明大一些只为对齐主机行为。
pub const MAX_PAYLOAD: usize = 1024 * 1024;
/// 本实现单包 payload 上限（编码/解码缓冲按此分配）。
pub const MAX_PAYLOAD_V1: usize = 4096;

/// `A_AUTH` arg0 values (adb/adb_auth.h).
pub const AUTH_TOKEN: u32 = 1;
pub const AUTH_SIGNATURE: u32 = 2;
pub const AUTH_RSAPUBLICKEY: u32 = 3;
pub const TOKEN_SIZE: usize = 20;

/// USB interface identifiers for the ADB function on an Android device.
pub const ADB_CLASS: u8 = 0xff;
pub const ADB_SUBCLASS: u8 = 0x42;
pub const ADB_PROTOCOL: u8 = 0x01;

pub const HEADER_LEN: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    OutputTooSmall,
    /// Buffer holds a partial packet; append more bytes and call again.
    NeedMore,
    BadMagic,
    PayloadTooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message<'a> {
    pub command: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub data: &'a [u8],
}

/// Sum of payload bytes, wrapping in u32 (adb's `calculate_apacket_checksum`).
pub fn checksum(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |acc, b| acc.wrapping_add(*b as u32))
}

pub fn command_name(command: u32) -> &'static str {
    match command {
        A_SYNC => "SYNC",
        A_CNXN => "CNXN",
        A_AUTH => "AUTH",
        A_OPEN => "OPEN",
        A_OKAY => "OKAY",
        A_CLSE => "CLSE",
        A_WRTE => "WRTE",
        A_STLS => "STLS",
        _ => "????",
    }
}

#[inline]
fn put_u32(dst: &mut [u8], v: u32) {
    dst[..4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn get_u32(src: &[u8]) -> u32 {
    u32::from_le_bytes([src[0], src[1], src[2], src[3]])
}

/// Serialize one ADB packet into `out`. Returns the number of bytes written.
pub fn encode(msg: Message<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    if msg.data.len() > MAX_PAYLOAD_V1 {
        return Err(WireError::PayloadTooLarge);
    }
    let total = HEADER_LEN + msg.data.len();
    if out.len() < total {
        return Err(WireError::OutputTooSmall);
    }

    put_u32(&mut out[0..4], msg.command);
    put_u32(&mut out[4..8], msg.arg0);
    put_u32(&mut out[8..12], msg.arg1);
    put_u32(&mut out[12..16], msg.data.len() as u32);
    // `data_check` 字段。
    //
    // 协议版本 0x01000001 叫 "skip checksum"：AOSP 明确规定主机必须把这个字段
    // 填 0，adbd 也不校验。我们原来填的是真实字节和 —— 多数 adbd 会忽略，
    // 但严格实现会因此丢弃整个报文（现象：签名内容完全正确，手机却一直回
    // 新 TOKEN、永远认证不过）。
    //
    // 填 0 在两种版本下都安全：0x01000000（带 checksum）的 adbd 也不会因为
    // checksum 不匹配而断开（AOSP 主机同样常在旧版本下写 0），
    // 而 0x01000001 下这是唯一正确值。
    put_u32(&mut out[16..20], 0);
    put_u32(&mut out[20..24], msg.command ^ 0xffff_ffff);
    out[HEADER_LEN..total].copy_from_slice(msg.data);
    Ok(total)
}

/// Parse one packet from the front of `buf`.
///
/// Returns the message (borrowing `buf`) and the number of bytes it occupies,
/// so the caller can drain exactly that many bytes from its receive buffer.
///
/// The checksum is deliberately **not** verified here: devices speaking
/// protocol 0x01000001 ("skip checksum") legitimately send `data_check = 0`,
/// and a host that only ever reads is not harmed by accepting either form.
/// Use [`checksum`] directly if strict verification is required.
pub fn decode(buf: &[u8]) -> Result<(Message<'_>, usize), WireError> {
    if buf.len() < HEADER_LEN {
        return Err(WireError::NeedMore);
    }

    let command = get_u32(&buf[0..4]);
    let magic = get_u32(&buf[20..24]);
    if magic != command ^ 0xffff_ffff {
        return Err(WireError::BadMagic);
    }

    let data_len = get_u32(&buf[12..16]) as usize;
    if data_len > MAX_PAYLOAD_V1 {
        return Err(WireError::PayloadTooLarge);
    }
    let total = HEADER_LEN + data_len;
    if buf.len() < total {
        return Err(WireError::NeedMore);
    }

    Ok((
        Message {
            command,
            arg0: get_u32(&buf[4..8]),
            arg1: get_u32(&buf[8..12]),
            data: &buf[HEADER_LEN..total],
        },
        total,
    ))
}

extern crate alloc;

pub mod session;
