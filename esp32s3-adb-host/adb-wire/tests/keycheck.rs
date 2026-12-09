//! 端到端校验：固件内嵌的那把 adbkey 私钥，配合固件使用的
//! `SigningKey::<Sha1>` 代码路径，能否产出 adbd 认可的标准
//! RSA-2048 / SHA-1 / PKCS#1 v1.5 签名。
//!
//! adbd 侧是 `RSA_verify(NID_sha1, token, 20, sig, 256, rsa)`，
//! 也就是说签名必须带 SHA1 的 DigestInfo 前缀 —— 这正是
//! `SigningKey::new()` 与 `new_unprefixed()` 的区别。

use rsa::pkcs1v15::{Signature, SigningKey, VerifyingKey};
use rsa::pkcs8::DecodePrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use sha1::Sha1;
use signature::{SignatureEncoding, Signer, Verifier};

const EMBEDDED_KEY_DER: &[u8] = include_bytes!("../../firmware/keys/adbkey.der");

#[test]
fn embedded_adbkey_produces_verifiable_pkcs1_sha1_signature() {
    let key = RsaPrivateKey::from_pkcs8_der(EMBEDDED_KEY_DER)
        .expect("adbkey.der 必须能被 rsa crate 解析");
    assert_eq!(key.size(), 256, "必须是 2048 位 RSA");

    // adbd 发来的 AUTH token 是 20 字节
    let token = [
        0x42, 0x11, 0xa3, 0x07, 0x9e, 0x55, 0x00, 0xde, 0xad, 0xbe,
        0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe,
    ];

    let signing = SigningKey::<Sha1>::new(key.clone());
    let sig = signing.sign(&token[..]);
    let bytes = sig.to_bytes();
    assert_eq!(bytes.len(), 256);

    // 用同一把密钥的公钥验签；若签名缺 DigestInfo 前缀，这里会失败
    let verifying = VerifyingKey::<Sha1>::new(RsaPublicKey::from(&key));
    let parsed = Signature::try_from(bytes.as_ref()).unwrap();
    verifying
        .verify(&token[..], &parsed)
        .expect("签名必须能被标准 PKCS#1 v1.5 SHA1 验签");
}

#[test]
fn signature_changes_with_token() {
    let key = RsaPrivateKey::from_pkcs8_der(EMBEDDED_KEY_DER).unwrap();
    let signing = SigningKey::<Sha1>::new(key);
    let a = signing.sign(&[1u8; 20][..]).to_bytes();
    let b = signing.sign(&[2u8; 20][..]).to_bytes();
    assert_ne!(a.as_ref(), b.as_ref());
}
