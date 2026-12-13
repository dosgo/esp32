//! 端到端校验：固件内嵌的那把 adbkey 私钥，配合固件使用的
//! `SigningKey::<Sha1>::sign_prehash` 代码路径，能否产出 adbd 认可的签名。
//!
//! **ADB 的约定与常规 RSA 签名不同**（AOSP）：
//! ```cpp
//! // client/auth.cpp       host 签名
//! RSA_sign(NID_sha1, token, 20, sig, &len, key);
//! // daemon/auth.cpp       adbd 验签
//! RSA_verify(NID_sha1, token, token_size /*20*/, sig, 256, rsa);
//! ```
//! `RSA_sign` / `RSA_verify` 收到的是**已经算好的摘要**，只套 DigestInfo
//! 前缀 + PKCS#1 v1.5 填充，不再哈希。所以 20 字节 token 本身就是 digest，
//! 对应 rsa crate 的 `PrehashSigner::sign_prehash` / `PrehashVerifier::verify_prehash`。
//! 用 `Signer::sign` / `Verifier::verify` 自签自验虽然能过，但 adbd 一定验不过
//! （表现：每次插拔都弹「允许 USB 调试」），所以这里必须按 adbd 语义验。

use rsa::pkcs1v15::{Signature, SigningKey, VerifyingKey};
use rsa::pkcs8::DecodePrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use sha1::Sha1;
use signature::hazmat::{PrehashSigner, PrehashVerifier};
use signature::{SignatureEncoding, Signer};

const EMBEDDED_KEY_DER: &[u8] = include_bytes!("../../firmware/keys/adbkey.der");
const EMBEDDED_KEY_PUB: &str = include_str!("../../firmware/keys/adbkey.pub");

const TOKEN: [u8; 20] = [
    0x42, 0x11, 0xa3, 0x07, 0x9e, 0x55, 0x00, 0xde, 0xad, 0xbe,
    0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe,
];

fn private_key() -> RsaPrivateKey {
    let key = RsaPrivateKey::from_pkcs8_der(EMBEDDED_KEY_DER)
        .expect("adbkey.der 必须能被 rsa crate 解析");
    assert_eq!(key.size(), 256, "必须是 2048 位 RSA");
    key
}

/// 按 adbd 的 `RSA_sign(NID_sha1, token, 20, ...)` 语义签名。
fn adb_sign(key: &RsaPrivateKey, token: &[u8]) -> Vec<u8> {
    let signing = SigningKey::<Sha1>::new(key.clone());
    let sig = signing.sign_prehash(token).unwrap();
    let bytes = sig.to_bytes();
    assert_eq!(bytes.len(), 256);
    bytes.to_vec()
}

#[test]
fn embedded_adbkey_produces_signature_adbd_would_accept() {
    let key = private_key();
    let bytes = adb_sign(&key, &TOKEN[..]);

    // adbd 侧等价于 RSA_verify(NID_sha1, token, 20, sig, 256, rsa)
    let verifying = VerifyingKey::<Sha1>::new(RsaPublicKey::from(&key));
    let parsed = Signature::try_from(bytes.as_slice()).unwrap();
    verifying
        .verify_prehash(&TOKEN[..], &parsed)
        .expect("签名必须能被 adbd 语义的验签接受（token 直接当 digest）");
}

/// 回归防线：常规 `sign(token)`（会先 SHA1(token)）**不能**被 adbd 验过。
/// 早期版本就错用了这条路径，20 个测试全过却每次都要手机点允许。
#[test]
fn ordinary_sha1_sign_must_not_verify_as_adb_signature() {
    let key = private_key();
    let signing = SigningKey::<Sha1>::new(key.clone());
    let wrong = signing.sign(&TOKEN[..]).to_bytes();

    let verifying = VerifyingKey::<Sha1>::new(RsaPublicKey::from(&key));
    let parsed = Signature::try_from(wrong.as_ref()).unwrap();
    assert!(
        verifying.verify_prehash(&TOKEN[..], &parsed).is_err(),
        "若此断言失败，说明签名路径又退化成了 SHA1(token) 再签"
    );
    assert_ne!(wrong.as_ref(), adb_sign(&key, &TOKEN[..]).as_slice());
}

#[test]
fn signature_changes_with_token() {
    let key = private_key();
    let a = adb_sign(&key, &[1u8; 20][..]);
    let b = adb_sign(&key, &[2u8; 20][..]);
    assert_ne!(a, b, "每次新 transport 的 token 不同，签名必须重算");
}

/// 极简 base64 解码（只用于解析 adbkey.pub，避免引入额外依赖）。
fn base64_decode(s: &str) -> Vec<u8> {
    fn val(c: u8) -> u32 {
        match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' => 0,
            _ => panic!("adbkey.pub 含非法 base64 字符"),
        }
    }
    let b = s.as_bytes();
    assert_eq!(b.len() % 4, 0, "base64 长度应为 4 的倍数");
    let mut out = Vec::new();
    for chunk in b.chunks(4) {
        let v = (val(chunk[0]) << 18)
            | (val(chunk[1]) << 12)
            | (val(chunk[2]) << 6)
            | val(chunk[3]);
        out.push((v >> 16) as u8);
        out.push((v >> 8) as u8);
        out.push(v as u8);
    }
    // adb pubkey blob 固定 524 字节，没有 padding；去掉末尾补出的 0 字节
    out.truncate(524);
    out
}

/// 回归防线：发出去的 `adbkey.pub` 必须和内嵌私钥是**同一把密钥**，且符合
/// AOSP `android_pubkey` 结构（524 字节，小端：len_words / n0inv / n[256] /
/// rr[256] / exponent）。曾出现 pub 是第三把不相干的 key、首字段写成 2048
/// 的情况 —— 用户勾了「始终允许」手机存的也是错公钥，验签必然失败。
#[test]
fn embedded_pubkey_matches_private_key_and_is_standard_adb_blob() {
    // "<base64 android_pubkey blob> <user@host>"
    let line = EMBEDDED_KEY_PUB.trim();
    let (b64, comment) = line.split_once(' ').expect("adbkey.pub 缺少 user@host 注释");
    assert!(!comment.is_empty(), "adbkey.pub 必须带 user@host 注释（adbd 按 C 字符串读）");

    let blob = base64_decode(b64);
    assert_eq!(blob.len(), 524, "android_pubkey blob 必须是 524 字节");

    let len_words = u32::from_le_bytes(blob[0..4].try_into().unwrap());
    assert_eq!(len_words, 64, "2048 位 = 64 个 32 位字， adb pubkey 首字段必须是 64");
    let exponent = u32::from_le_bytes(blob[520..524].try_into().unwrap());
    assert_eq!(exponent, 65537, "adb keygen 固定用 e=65537");

    let key = private_key();
    let n_le = key.n().to_bytes_le();
    assert_eq!(
        blob[8..264],
        n_le[..],
        "adbkey.pub 的 modulus 与 adbkey.der 私钥不一致：手机记住的公钥验不了板子的签名"
    );
}
