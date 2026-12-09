//! ADB host 私钥：对 adbd 发来的 20 字节 AUTH token 做 RSA-2048 / SHA-1
//! PKCS#1 v1.5 签名。
//!
//! 密钥由 `adb keygen` 生成（tools/gen_key.py），格式与 PC 上 adb 用的完全一致，
//! 手机弹出的「允许 USB 调试吗」认的就是这把 key 的公钥。
//!
//! PKCS#1 v1.5 签名是确定性的，不需要 RNG，因此 no_std / Xtensa 上不用
//! 引入 getrandom。

extern crate alloc;

use alloc::vec::Vec;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::RsaPrivateKey;
use sha1::Sha1;
use signature::{SignatureEncoding, Signer};

pub struct AdbKey {
    key: RsaPrivateKey,
}

impl AdbKey {
    pub fn from_der(der: &[u8]) -> Result<Self, &'static str> {
        let key = RsaPrivateKey::from_pkcs8_der(der)
            .map_err(|_| "adbkey.der 解析失败（应为 PKCS#8 DER）")?;
        if key.size() != 256 {
            return Err("adbkey 不是 2048 位 RSA 密钥");
        }
        Ok(Self { key })
    }

    /// 返回 256 字节签名，作为 `A_AUTH / AUTH_SIGNATURE` 的 payload。
    pub fn sign_token(&self, token: &[u8]) -> Result<Vec<u8>, &'static str> {
        let signing_key = SigningKey::<Sha1>::new(self.key.clone());
        let sig = signing_key.sign(token);
        let bytes = sig.to_bytes().to_vec();
        if bytes.len() != 256 {
            return Err("RSA 签名长度异常");
        }
        Ok(bytes)
    }
}
