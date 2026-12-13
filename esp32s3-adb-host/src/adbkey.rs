//! ADB host 私钥：对 adbd 发来的 20 字节 AUTH token 做 RSA-2048 / SHA-1
//! PKCS#1 v1.5 签名。
//!
//! 密钥由 `adb keygen` 生成（tools/gen_key.py），格式与 PC 上 adb 用的完全一致，
//! 手机弹出的「允许 USB 调试吗」认的就是这把 key 的公钥。
//!
//! **ADB 的签名约定（AOSP）与常规 RSA 签名不同**：
//! `client/auth.cpp` 是 `RSA_sign(NID_sha1, token, 20, sig, &len, key)`，
//! `daemon/auth.cpp` 是 `RSA_verify(NID_sha1, token, 20, sig, 256, key)`。
//! 这两个 API 的第二个参数是**已经算好的摘要**，它们只负责套上 SHA-1 的
//! DigestInfo 前缀 + PKCS#1 v1.5 填充，**不会再对 token 做一次 SHA-1**。
//! 换句话说 ADB 把 20 字节 token 直接当成 SHA-1 digest。
//! 因此这里必须用 `sign_prehash(token)`，不能用 `sign(token)`（后者会先
//! SHA1(token) 再签，adbd 永远验不过，每次都要用户点「允许 USB 调试」）。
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
use signature::hazmat::PrehashSigner;
use signature::SignatureEncoding;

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
    ///
    /// `token` 必须是 adbd 发来的 20 字节 AUTH TOKEN，且会被**直接当作 SHA-1
    /// digest**（不再哈希）。`SigningKey::<Sha1>::new()` 保证生成的 DigestInfo
    /// 前缀是 SHA-1 的 OID，与 `RSA_sign(NID_sha1, ...)` 一致。
    pub fn sign_token(&self, token: &[u8]) -> Result<Vec<u8>, &'static str> {
        if token.len() != 20 {
            return Err("AUTH token 必须是 20 字节");
        }
        let signing_key = SigningKey::<Sha1>::new(self.key.clone());
        let sig = signing_key
            .sign_prehash(token)
            .map_err(|_| "RSA 签名失败")?;
        let bytes = sig.to_bytes().to_vec();
        if bytes.len() != 256 {
            return Err("RSA 签名长度异常");
        }
        Ok(bytes)
    }
}
