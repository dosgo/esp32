//! 用模拟 adbd 跑一遍完整握手，验证状态机（不需要真手机）。

use adb_wire::session::{AdbHost, Phase, TokenSigner};
use adb_wire::*;

struct FakeSigner;

impl TokenSigner for FakeSigner {
    fn sign(&self, token: &[u8]) -> Result<Vec<u8>, &'static str> {
        // 让签名内容依赖 token，顺便验证 token 被原样传进来
        let mut sig = vec![token[0]; 256];
        sig[1] = 0x5a;
        Ok(sig)
    }
}

fn pkt(command: u32, arg0: u32, arg1: u32, data: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; HEADER_LEN + data.len()];
    let n = encode(
        Message {
            command,
            arg0,
            arg1,
            data,
        },
        &mut buf,
    )
    .unwrap();
    buf.truncate(n);
    buf
}

fn msg(p: &[u8]) -> Message<'_> {
    decode(p).unwrap().0
}

#[test]
fn full_handshake_auth_open_write_close() {
    let signer = FakeSigner;
    // 公钥发送用全局标记限制「一次上电只弹一次」，测试之间必须重置，
    // 否则前一个测试把它置 true 后，这个测试就拿不到公钥包了。
    adb_wire::session::allow_reprompt_publickey();
    let mut host = AdbHost::new(&signer, b"PUBKEY esp32s3@local", "getprop ro.product.model");

    // host 先发 CNXN，banner 必须带 features=
    let start = host.start();
    assert_eq!(msg(&start).command, A_CNXN);
    assert!(msg(&start).data.starts_with(b"host::features="));
    assert_eq!(host.phase(), Phase::WaitCnxn);

    // 第一轮 device 要求认证：TOKEN(20) -> 只回签名，绝不能带公钥
    let (resp, fin) = host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x42; 20])).unwrap();
    assert!(fin.is_none());
    assert_eq!(resp.len(), 1, "第一次 TOKEN 只回签名");
    assert_eq!(msg(&resp[0]).command, A_AUTH);
    assert_eq!(msg(&resp[0]).arg0, AUTH_SIGNATURE);
    assert_eq!(msg(&resp[0]).data.len(), 256);
    assert_eq!(msg(&resp[0]).data[0], 0x42);
    assert_eq!(host.phase(), Phase::WaitCnxn);

    // 验签失败，device 再发一个 TOKEN -> 只回公钥（一个 TOKEN 一个 AUTH 应答）
    let (resp, _) = host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x42; 20])).unwrap();
    assert_eq!(resp.len(), 1, "第二次 TOKEN 只回公钥，不能再回签名");
    assert_eq!(msg(&resp[0]).arg0, AUTH_RSAPUBLICKEY);
    // pubkey 必须以 NUL 结尾（adbd 按 C 字符串读）
    assert_eq!(msg(&resp[0]).data, b"PUBKEY esp32s3@local\0");

    // 用户在手机上点了「一律允许」-> device 回 CNXN
    let (resp, _) = host
        .feed(&pkt(
            A_CNXN,
            A_VERSION,
            4096,
            b"device::ro.product.model=Pixel\0",
        ))
        .unwrap();
    assert_eq!(host.phase(), Phase::WaitOkay);
    assert_eq!(resp.len(), 1);
    assert_eq!(msg(&resp[0]).command, A_OPEN);
    assert_eq!(msg(&resp[0]).arg0, 1);
    assert_eq!(msg(&resp[0]).data, b"shell:getprop ro.product.model\0");

    // device OKAY(remote_id=7, local_id=1)
    let (resp, _) = host.feed(&pkt(A_OKAY, 7, 1, &[])).unwrap();
    assert!(resp.is_empty());
    assert_eq!(host.phase(), Phase::Receiving);

    // WRTE 被 USB 拆成两段喂进来：前半截不能产生任何响应
    let wrte = pkt(A_WRTE, 7, 1, b"Pixel 8\n");
    let (resp, fin) = host.feed(&wrte[..10]).unwrap();
    assert!(resp.is_empty());
    assert!(fin.is_none());
    let (resp, fin) = host.feed(&wrte[10..]).unwrap();
    assert!(fin.is_none());
    assert_eq!(msg(&resp[0]).command, A_OKAY);
    assert_eq!(msg(&resp[0]).arg0, 1); // local id
    assert_eq!(msg(&resp[0]).arg1, 7); // remote id

    // CLSE -> 收齐 shell 输出，并回到 Idle 以便继续下一条命令
    let (resp, fin) = host.feed(&pkt(A_CLSE, 7, 1, &[])).unwrap();
    assert_eq!(fin.unwrap(), b"Pixel 8\n".to_vec());
    assert_eq!(msg(&resp[0]).command, A_CLSE);
    assert_eq!(host.phase(), Phase::Idle);
}

#[test]
fn second_command_reuses_authenticated_connection() {
    let signer = FakeSigner;
    let mut host = AdbHost::new(&signer, b"KEY", "cmd_one");

    // 已授权：device 直接回 CNXN，第一条命令走 OPEN
    let (resp, _) = host
        .feed(&pkt(A_CNXN, A_VERSION, 4096, b"device::\0"))
        .unwrap();
    assert_eq!(msg(&resp[0]).data, b"shell:cmd_one\0");

    host.feed(&pkt(A_OKAY, 7, 1, &[])).unwrap();
    host.feed(&pkt(A_WRTE, 7, 1, b"out1\n")).unwrap();
    let (_, fin) = host.feed(&pkt(A_CLSE, 7, 1, &[])).unwrap();
    assert_eq!(fin.unwrap(), b"out1\n".to_vec());
    assert_eq!(host.phase(), Phase::Idle);

    // 换命令后应当能直接再 OPEN，不需要重新认证
    host.set_service("cmd_two");
    let open = host.open_service().expect("已认证应能发 OPEN");
    assert_eq!(msg(&open).data, b"shell:cmd_two\0");
    let local2 = msg(&open).arg0;
    assert_eq!(host.phase(), Phase::WaitOkay);

    host.feed(&pkt(A_OKAY, 9, local2, &[])).unwrap();
    host.feed(&pkt(A_WRTE, 9, local2, b"out2\n")).unwrap();
    let (_, fin) = host.feed(&pkt(A_CLSE, 9, local2, &[])).unwrap();
    assert_eq!(fin.unwrap(), b"out2\n".to_vec());
}

#[test]
fn open_service_refused_before_auth() {
    let signer = FakeSigner;
    let mut host = AdbHost::new(&signer, b"KEY", "cmd");
    // 还没认证，不应该允许直接 OPEN
    assert!(host.open_service().is_none());
}

#[test]
fn auth_is_two_step_signature_then_public_key() {
    let signer = FakeSigner;
    let mut host = AdbHost::new(&signer, b"KEY esp32s3@local", "id");

    // 第一次 TOKEN：只发签名（每个 token 都要重新签）
    let (resp, _) = host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x11; 20])).unwrap();
    assert_eq!(resp.len(), 1);
    assert_eq!(msg(&resp[0]).arg0, AUTH_SIGNATURE);
    assert_eq!(msg(&resp[0]).data[0], 0x11);

    // 第二次 TOKEN：私钥已用尽，只发公钥，且绝不与签名同轮发出
    let (resp, _) = host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x22; 20])).unwrap();
    assert_eq!(resp.len(), 1, "一个 TOKEN 只能回一个 AUTH 包");
    assert_eq!(msg(&resp[0]).arg0, AUTH_RSAPUBLICKEY);
    assert_eq!(msg(&resp[0]).data, b"KEY esp32s3@local\0");

    // 第三次 TOKEN：继续重签名，但公钥不再重复发
    let (resp, _) = host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x33; 20])).unwrap();
    assert_eq!(resp.len(), 1);
    assert_eq!(msg(&resp[0]).arg0, AUTH_SIGNATURE);
    assert_eq!(msg(&resp[0]).data[0], 0x33);

    assert_eq!(host.phase(), Phase::WaitCnxn);
}

#[test]
fn replug_allows_public_key_again() {
    // 回归「拔掉再插手机就不行」：新连接必须重新获得一次发公钥的机会，
    // 否则 adbd 不会弹授权框，只能在 TOKEN 循环里空转。
    let signer = FakeSigner;
    let first = AdbHost::new(&signer, b"KEY", "id");
    drop(first);
    let mut host = AdbHost::new(&signer, b"KEY esp32s3@local", "id");
    host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x11; 20])).unwrap();
    let (resp, _) = host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x22; 20])).unwrap();
    assert_eq!(resp.len(), 1);
    assert_eq!(msg(&resp[0]).arg0, AUTH_RSAPUBLICKEY, "重插后公钥必须还能发出去");
}

#[test]
fn timeout_pubkey_and_token_pubkey_are_mutually_exclusive() {
    // 固件在 IN 超时时会调 pending_publickey() 补发公钥；此后收到 TOKEN
    // 不能再走「发公钥」分支，否则同一个连接会弹两次授权框。
    let signer = FakeSigner;
    let mut host = AdbHost::new(&signer, b"KEY", "id");
    host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x11; 20])).unwrap();
    assert!(host.awaiting_second_token());

    let pk = host.pending_publickey().expect("超时后应能补发公钥");
    assert_eq!(msg(&pk).arg0, AUTH_RSAPUBLICKEY);
    assert!(!host.awaiting_second_token());
    assert!(host.pending_publickey().is_none(), "不能补发第二次");

    let (resp, _) = host.feed(&pkt(A_AUTH, AUTH_TOKEN, 0, &[0x22; 20])).unwrap();
    assert_eq!(resp.len(), 1);
    assert_eq!(msg(&resp[0]).arg0, AUTH_SIGNATURE, "补发过公钥后只回签名");
}

#[test]
fn already_trusted_key_skips_auth_entirely() {
    let signer = FakeSigner;
    let mut host = AdbHost::new(&signer, b"KEY", "id");
    let (resp, _) = host
        .feed(&pkt(A_CNXN, A_VERSION, 4096, b"device::\0"))
        .unwrap();
    assert_eq!(resp.len(), 1);
    assert_eq!(msg(&resp[0]).command, A_OPEN);
}

#[test]
fn multiple_wrte_packets_are_concatenated() {
    let signer = FakeSigner;
    let mut host = AdbHost::new(&signer, b"KEY", "id");
    host.feed(&pkt(A_CNXN, A_VERSION, 4096, b"device::\0"))
        .unwrap();
    host.feed(&pkt(A_OKAY, 7, 1, &[])).unwrap();
    host.feed(&pkt(A_WRTE, 7, 1, b"one\n")).unwrap();
    host.feed(&pkt(A_WRTE, 7, 1, b"two\n")).unwrap();
    let (_, fin) = host.feed(&pkt(A_CLSE, 7, 1, &[])).unwrap();
    assert_eq!(fin.unwrap(), b"one\ntwo\n".to_vec());
}

#[test]
fn stale_packets_from_previous_command_are_ignored() {
    let signer = FakeSigner;
    let mut host = AdbHost::new(&signer, b"KEY", "first");

    let (resp, _) = host
        .feed(&pkt(A_CNXN, A_VERSION, 4096, b"device::\0"))
        .unwrap();
    let first_local = msg(&resp[0]).arg0;
    host.feed(&pkt(A_OKAY, 7, first_local, &[])).unwrap();
    host.feed(&pkt(A_WRTE, 7, first_local, b"old\n")).unwrap();
    host.feed(&pkt(A_CLSE, 7, first_local, &[])).unwrap();

    host.set_service("second");
    let open = host.open_service().unwrap();
    let second_local = msg(&open).arg0;
    assert_ne!(first_local, second_local, "每条命令必须使用不同 local id");

    // 上一条流迟到的数据和关闭包不能污染或结束第二条命令。
    let (resp, fin) = host.feed(&pkt(A_WRTE, 7, first_local, b"stale\n")).unwrap();
    assert!(resp.is_empty());
    assert!(fin.is_none());
    let (resp, fin) = host.feed(&pkt(A_CLSE, 7, first_local, &[])).unwrap();
    assert!(resp.is_empty());
    assert!(fin.is_none());

    host.feed(&pkt(A_OKAY, 9, second_local, &[])).unwrap();
    host.feed(&pkt(A_WRTE, 9, second_local, b"fresh\n"))
        .unwrap();
    let (_, fin) = host.feed(&pkt(A_CLSE, 9, second_local, &[])).unwrap();
    assert_eq!(fin.unwrap(), b"fresh\n".to_vec());
}
