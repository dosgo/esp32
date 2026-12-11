use adb_wire::*;

/// Golden header computed by hand from AOSP adb/adb.h, independent of `encode`.
/// CNXN(version=0x01000000, max_payload=4096, payload="host::\0")
#[test]
fn cnxn_header_matches_aosp_layout() {
    let mut buf = [0u8; 64];
    let n = encode(
        Message {
            command: A_CNXN,
            arg0: A_VERSION,
            arg1: 4096,
            data: b"host::\0",
        },
        &mut buf,
    )
    .unwrap();

    // command "CNXN" | version | max_payload | len=7 | check=0 | magic
    // version = 0x01000001（skip checksum，对齐 AOSP 2017 起的行为）
    // skip 模式下 data_check 必须是 0 —— 填真实字节和会让严格实现的 adbd
    // 直接丢弃报文（签名完全正确却永远认证不过，就是踩了这个）。
    let expected_header: [u8; 24] = [
        0x43, 0x4e, 0x58, 0x4e, // 0x4e584e43 LE = "CNXN"
        0x01, 0x00, 0x00, 0x01, // 0x01000001 LE
        0x00, 0x10, 0x00, 0x00, // 4096 LE
        0x07, 0x00, 0x00, 0x00, // payload length
        0x00, 0x00, 0x00, 0x00, // data_check = 0（skip checksum）
        0xbc, 0xb1, 0xa7, 0xb1, // command ^ 0xffffffff LE
    ];
    assert_eq!(&buf[..24], &expected_header);
    assert_eq!(&buf[24..n], b"host::\0");
    assert_eq!(n, 31);
}

#[test]
fn constants_match_aosp_adb_h() {
    assert_eq!(A_SYNC, 0x434e5953);
    assert_eq!(A_CNXN, 0x4e584e43);
    assert_eq!(A_AUTH, 0x48545541);
    assert_eq!(A_OPEN, 0x4e45504f);
    assert_eq!(A_OKAY, 0x59414b4f);
    assert_eq!(A_CLSE, 0x45534c43);
    assert_eq!(A_WRTE, 0x45545257);
    assert_eq!(A_VERSION, 0x01000001);
    assert_eq!((ADB_CLASS, ADB_SUBCLASS, ADB_PROTOCOL), (0xff, 0x42, 0x01));
}

#[test]
fn checksum_is_plain_byte_sum() {
    assert_eq!(checksum(b""), 0);
    assert_eq!(checksum(b"host::\0"), 562);
    assert_eq!(checksum(&[0xff; 3]), 765);
}

#[test]
fn roundtrip_with_nonempty_payload() {
    let mut buf = [0u8; 128];
    let n = encode(
        Message {
            command: A_OPEN,
            arg0: 7,
            arg1: 0,
            data: b"shell:getprop ro.product.model\0",
        },
        &mut buf,
    )
    .unwrap();
    let (msg, used) = decode(&buf[..n]).unwrap();
    assert_eq!(used, n);
    assert_eq!(msg.command, A_OPEN);
    assert_eq!(msg.arg0, 7);
    assert_eq!(msg.arg1, 0);
    assert_eq!(msg.data, b"shell:getprop ro.product.model\0");
}

#[test]
fn roundtrip_empty_payload() {
    let mut buf = [0u8; 24];
    let n = encode(
        Message {
            command: A_OKAY,
            arg0: 1,
            arg1: 2,
            data: &[],
        },
        &mut buf,
    )
    .unwrap();
    assert_eq!(n, 24);
    let (msg, used) = decode(&buf).unwrap();
    assert_eq!(used, 24);
    assert_eq!(msg.command, A_OKAY);
    assert_eq!(msg.data, &[]);
}

#[test]
fn partial_buffer_returns_need_more() {
    let mut buf = [0u8; 64];
    let n = encode(
        Message {
            command: A_WRTE,
            arg0: 1,
            arg1: 2,
            data: b"hello",
        },
        &mut buf,
    )
    .unwrap();
    assert_eq!(decode(&buf[..10]), Err(WireError::NeedMore));
    assert_eq!(decode(&buf[..23]), Err(WireError::NeedMore));
    assert_eq!(decode(&buf[..n - 1]), Err(WireError::NeedMore));
    assert!(decode(&buf[..n]).is_ok());
}

#[test]
fn trailing_bytes_are_left_for_next_packet() {
    let mut buf = [0u8; 128];
    let a = encode(
        Message { command: A_OKAY, arg0: 1, arg1: 2, data: &[] },
        &mut buf,
    )
    .unwrap();
    let b = encode(
        Message { command: A_CLSE, arg0: 3, arg1: 4, data: &[] },
        &mut buf[a..],
    )
    .unwrap();

    let (first, used) = decode(&buf[..a + b]).unwrap();
    assert_eq!(first.command, A_OKAY);
    assert_eq!(used, a);
    let (second, used2) = decode(&buf[used..a + b]).unwrap();
    assert_eq!(second.command, A_CLSE);
    assert_eq!(used2, b);
}

#[test]
fn bad_magic_and_oversized_payload_are_rejected() {
    let mut buf = [0u8; 32];
    encode(
        Message { command: A_OKAY, arg0: 1, arg1: 2, data: &[] },
        &mut buf,
    )
    .unwrap();
    buf[20] ^= 1;
    assert_eq!(decode(&buf), Err(WireError::BadMagic));

    buf[20] ^= 1;
    buf[12..16].copy_from_slice(&5000u32.to_le_bytes());
    assert_eq!(decode(&buf), Err(WireError::PayloadTooLarge));
}

#[test]
fn too_small_output_is_reported() {
    let mut small = [0u8; 10];
    assert_eq!(
        encode(
            Message { command: A_CNXN, arg0: 0, arg1: 0, data: b"x" },
            &mut small,
        ),
        Err(WireError::OutputTooSmall)
    );
}
