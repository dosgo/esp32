//! ADB host 会话状态机：CNXN -> AUTH -> OPEN shell: -> WRTE/OKAY -> CLSE
//!
//! 平台无关（只依赖报文编解码 + alloc），USB 收发由固件负责。
//! 放在协议层是为了能在 PC 上跑完整的握手模拟测试。
//!
//! 认证：adbd 发 `A_AUTH(TOKEN, 20 bytes)`，host 用 RSA 私钥签名后回
//! `A_AUTH(SIGNATURE)`，并**紧接着**回 `A_AUTH(RSAPUBLICKEY)`。这与 AOSP
//! `adb_auth_host.cpp` 一致：公钥已被信任时 device 会忽略第二个包；未被信任
//! 时用它弹出「允许 USB 调试吗」。若用户还没点，device 会再发一个 TOKEN，
//! 本状态机会再回一轮，直到收到 CNXN。

use crate::*;
use alloc::{vec, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

/// **当前这一次 ADB 连接**（= 一个 AdbHost 实例）内是否已经发过公钥。
///
/// 用全局标记是为了让 `pending_publickey()`（固件侧的超时补发路径）和
/// `feed()` 共享同一份状态，避免两条路径各自发一次公钥导致连环弹窗。
///
/// 但它**不能跨连接存活**：拔掉再插手机会新建 transport、生成新的 20 字节
/// token，手机若需要重新授权就必须能再发一次 RSAPUBLICKEY。以前这里写成
/// 「整个上电周期只发一次」且从不清零，重插后正常发公钥的路径被永久堵死，
/// 只剩 1.2s 超时分支能补发 —— 这就是「重新插手机就不行」的直接原因。
/// 现在由 `AdbHost::new()`（每次 run() 重新枚举时调用）自动复位，
/// 即语义改为「一次连接只弹一次」，对齐 AOSP `send_auth_response()` 的
/// per-transport 私钥遍历。
static PUBKEY_SENT_GLOBAL: AtomicBool = AtomicBool::new(false);

/// 允许下一次公钥发送（用户点了「取消」之后想再试时用）。
/// Web 的 `/reauth` 和固件在 ADB 会话结束时都会调它，配合拔插手机再弹一次窗。
pub fn allow_reprompt_publickey() {
    PUBKEY_SENT_GLOBAL.store(false, Ordering::Release);
}

/// CNXN banner。裸 `host::` 不带 features 时部分 ROM 会直接断链，
/// 但特性列表过长/含不认识项也可能被拒。先只声明最小的 `shell_v2,cmd`。
const HOST_BANNER: &[u8] = b"host::features=shell_v2,cmd\0";

pub trait TokenSigner {
    fn sign(&self, token: &[u8]) -> Result<Vec<u8>, &'static str>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// 已发 CNXN，等 device 回 CNXN（认证通过）
    WaitCnxn,
    /// 已发 OPEN，等 device 的 OKAY
    WaitOkay,
    /// 正在收 WRTE
    Receiving,
    /// 上一条命令已结束，可以发下一条 OPEN
    Idle,
    /// 旧语义（已废弃，仅供测试兼容）：会话终结
    Done,
}

pub struct AdbHost<'a, S: TokenSigner> {
    signer: &'a S,
    rx: Vec<u8>,
    /// adbkey.pub 全文 + 结尾 NUL（adbd 按 C 字符串解析）
    pubkey_payload: Vec<u8>,
    /// 当前要执行的 shell 命令（每次 OPEN 前由 `set_service` 更新）
    service: Vec<u8>,
    phase: Phase,
    /// 当前 shell 流的 host local id。每次 OPEN 都递增，避免上一条命令迟到的
    /// WRTE/CLSE 被误当成新命令的响应。
    local_id: u32,
    next_local_id: u32,
    remote_id: u32,
    shell_out: Vec<u8>,
    /// 是否已经回过 A_AUTH(SIGNATURE)。
    /// 第一次 TOKEN 回签名，第二次 TOKEN 回公钥 —— 两者绝不能合并发送。
    signature_sent: bool,
    /// 是否已把 RSAPUBLICKEY 发出去（避免重复弹窗）。
    publickey_sent: bool,
    /// 本轮 feed 刚发过公钥。
    pubkey_just_sent: bool,
}

impl<'a, S: TokenSigner> AdbHost<'a, S> {
    pub fn new(signer: &'a S, pubkey_blob: &[u8], service: &str) -> Self {
        // 新会话 = 新 USB 连接 = 新 transport：公钥额度必须一起复位，
        // 否则重插手机后再也发不出 RSAPUBLICKEY，手机不会弹授权框。
        PUBKEY_SENT_GLOBAL.store(false, Ordering::Release);
        let mut pubkey_payload = Vec::with_capacity(pubkey_blob.len() + 1);
        pubkey_payload.extend_from_slice(pubkey_blob);
        pubkey_payload.push(0);
        Self {
            signer,
            rx: Vec::new(),
            pubkey_payload,
            service: service.as_bytes().to_vec(),
            phase: Phase::WaitCnxn,
            local_id: 0,
            next_local_id: 1,
            remote_id: 0,
            shell_out: Vec::new(),
            signature_sent: false,
            publickey_sent: false,
            pubkey_just_sent: false,
        }
    }

    /// 换一条命令并让会话回到「可以立即 OPEN」的状态。
    /// 认证（signature_sent / publickey_sent）保持不变：同一次 USB 连接内
    /// 只需要认证一次，之后每条命令复用已建立的 trust。
    pub fn set_service(&mut self, service: &str) {
        self.service.clear();
        self.service.extend_from_slice(service.as_bytes());
        self.remote_id = 0;
        self.shell_out.clear();
        // Done / WaitOkay / Receiving 都归位到 WaitCnxn 之外的「可开单」态：
        // 用 WaitCnxn 表示「等 device 的 CNXN 后再 OPEN」，若已经认证过就直接
        // 设为 WaitCnxn 也不会阻塞，因为 `open_service()` 显式发起。
    }

    /// 直接生成一条 OPEN（已认证过的连接上执行新命令时用）。
    pub fn open_service(&mut self) -> Option<Vec<u8>> {
        if self.phase != Phase::Idle {
            return None;
        }
        Some(self.begin_service())
    }

    fn begin_service(&mut self) -> Vec<u8> {
        self.local_id = self.next_local_id;
        self.next_local_id = self.next_local_id.wrapping_add(1).max(1);
        self.remote_id = 0;
        self.shell_out.clear();
        self.phase = Phase::WaitOkay;
        let mut svc = Vec::with_capacity(self.service.len() + 7);
        svc.extend_from_slice(b"shell:");
        svc.extend_from_slice(&self.service);
        svc.push(0);
        packet(A_OPEN, self.local_id, 0, &svc)
    }

    /// 是否已完成认证（可以自由发 OPEN）。
    /// 认证成功的标志是 device 回了 CNXN（phase 越过 WaitCnxn）或已回过签名。
    pub fn is_authenticated(&self) -> bool {
        !matches!(self.phase, Phase::WaitCnxn)
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// 诊断用：是否已回过签名
    pub fn signature_sent(&self) -> bool {
        self.signature_sent
    }

    /// 诊断用：是否已发过公钥
    pub fn publickey_sent(&self) -> bool {
        self.publickey_sent
    }

    /// 连接建立后第一个要发的包：CNXN(host banner)。
    ///
    /// banner 用完整的 `host::features=...` 形式（对齐 Go libadb 的
    /// SYSTEM_IDENTITY_STRING_HOST）。裸 `host::` 部分 ROM 会直接断链。
    pub fn start(&mut self) -> Vec<u8> {
        packet(A_CNXN, A_VERSION, MAX_PAYLOAD as u32, HOST_BANNER)
    }

    /// 本轮 feed 是否刚把公钥发出去（供固件判断要不要补发 CNXN 试探）。
    pub fn just_sent_publickey(&self) -> bool {
        self.pubkey_just_sent
    }

    /// 当前是否已发过签名、正在等手机回新 token。
    /// 若手机不回，固件侧要主动调 `pending_publickey()` 补发公钥
    /// （等价于 AOSP「私钥都用完了，发公钥」的语义）。
    pub fn awaiting_second_token(&self) -> bool {
        self.signature_sent && !self.publickey_sent
    }

    /// 主动生成公钥包（AOSP 的 send_auth_publickey）。
    /// adbd 收到它才会把公钥交给 framework 弹出「允许 USB 调试」。
    pub fn pending_publickey(&mut self) -> Option<Vec<u8>> {
        if !self.signature_sent || self.publickey_sent {
            return None;
        }
        self.publickey_sent = true;
        // 和 feed() 共用同一份状态：超时补发过公钥后，后面的 TOKEN 不能再
        // 走「发公钥」分支，否则同一个连接里会弹两次授权框。
        PUBKEY_SENT_GLOBAL.store(true, Ordering::Release);
        Some(packet(
            A_AUTH,
            AUTH_RSAPUBLICKEY,
            0,
            &self.pubkey_payload,
        ))
    }

    /// 喂入 USB bulk IN 收到的原始字节，返回 (待发 ADB 包列表, shell 最终输出)。
    /// USB 包可能只装下半个 ADB 报文，所以内部自行累积重组。
    pub fn feed(
        &mut self,
        bytes: &[u8],
    ) -> Result<(Vec<Vec<u8>>, Option<Vec<u8>>), &'static str> {
        self.rx.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut finished = None;
        self.pubkey_just_sent = false;

        loop {
            let parsed = match decode(&self.rx) {
                Ok((msg, used)) => Some((
                    msg.command,
                    msg.arg0,
                    msg.arg1,
                    msg.data.to_vec(),
                    used,
                )),
                Err(WireError::NeedMore) => None,
                // 流错位或非法长度：清空重来，等下一个完整报文
                Err(_) => {
                    self.rx.clear();
                    return Err("ADB 报文解析失败");
                }
            };
            let (command, arg0, arg1, data, used) = match parsed {
                Some(v) => v,
                None => break,
            };
            self.rx.drain(..used);

            match command {
                A_AUTH if arg0 == AUTH_TOKEN => {
                    if data.len() != TOKEN_SIZE {
                        continue;
                    }
                    // 【协议要求：一个 TOKEN 只能回一个 AUTH 包】
                    //
                    // AOSP `client/auth.cpp` 的 send_auth_response()：
                    //   - 还有可用私钥 -> 只回 AUTH_SIGNATURE
                    //   - 私钥用尽     -> 只回 AUTH_RSAPUBLICKEY
                    // 两者**互斥**。以前这里第二轮 TOKEN 同时 push 签名和公钥，
                    // adbd 会把公钥当作对下一个 TOKEN 的响应，token/应答错位，
                    // 且 failed_auth_attempts 白白多涨一轮。
                    let send_pubkey = self.signature_sent
                        && !self.publickey_sent
                        && !PUBKEY_SENT_GLOBAL.swap(true, Ordering::AcqRel);

                    if send_pubkey {
                        // 这一轮只发公钥，不发签名。adbd 的 A_AUTH/RSAPUBLICKEY
                        // 分支不依赖 token，收到就交给 framework 弹授权框。
                        self.publickey_sent = true;
                        self.pubkey_just_sent = true;
                        out.push(packet(
                            A_AUTH,
                            AUTH_RSAPUBLICKEY,
                            0,
                            &self.pubkey_payload,
                        ));
                    } else {
                        // 每次收到 TOKEN 都用它重新签名。adbd 验的是
                        // 「最近一次发出去的 token」，复用旧签名必然失败。
                        let sig = self.signer.sign(&data)?;
                        out.push(packet(A_AUTH, AUTH_SIGNATURE, 0, &sig));
                    }
                    self.signature_sent = true;
                }

                A_CNXN if self.phase == Phase::WaitCnxn => {
                    out.push(self.begin_service());
                }

                A_OKAY if self.phase == Phase::WaitOkay && arg0 != 0 && arg1 == self.local_id => {
                    // device 回的 OKAY: arg0 = 它的 remote id, arg1 = 我们的 local id
                    self.remote_id = arg0;
                    self.phase = Phase::Receiving;
                }

                A_WRTE
                    if self.phase == Phase::Receiving
                        && arg0 == self.remote_id
                        && arg1 == self.local_id =>
                {
                    self.shell_out.extend_from_slice(&data);
                    // 每个 WRTE 都要回 OKAY，否则 adbd 会因为流控停发
                    out.push(packet(A_OKAY, self.local_id, self.remote_id, &[]));
                }

                A_CLSE
                    if matches!(self.phase, Phase::WaitOkay | Phase::Receiving)
                        && arg1 == self.local_id
                        && (self.remote_id == 0 || arg0 == self.remote_id) =>
                {
                    // 命令结束。回到 Idle 等待下一条命令，而不是把整个会话判死，
                    // 这样一条 USB 连接上可以连续执行任意多条 shell。
                    self.phase = Phase::Idle;
                    finished = Some(core::mem::take(&mut self.shell_out));
                    out.push(packet(A_CLSE, self.local_id, arg0, &[]));
                }

                _ => {}
            }
        }

        Ok((out, finished))
    }
}

fn packet(command: u32, arg0: u32, arg1: u32, data: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; HEADER_LEN + data.len()];
    let n = encode(Message { command, arg0, arg1, data }, &mut buf)
        .expect("packet buffer is sized to header + payload");
    buf.truncate(n);
    buf
}
