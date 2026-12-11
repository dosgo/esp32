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

/// 兼容旧调用：现在公钥按连接粒度控制（实例级 `publickey_sent`），
/// 已不需要全局标记。保留这个函数只是为了让 `/reauth` 接口不用改。
pub fn allow_reprompt_publickey() {
    // 空实现：每次新建 AdbHost 时 publickey_sent 本来就是 false，
    // 拔插一次就会重新获得一次发送公钥的机会。
}

/// CNXN banner。
///
/// **banner 必须尽量对齐 AOSP 的 host banner**。实测对比（同一台手机）：
///   - PC adb 的 CNXN banner 长度 **286 字节**，一次被接受
///   - 我们原来只发 `host::features=shell_v2,cmd`（28 字节），
///     手机反复要求认证、永远验收不过
///
/// 原因：adbd 会解析 host 声明的 features 列表来决定走哪条握手分支。
/// banner 过于简陋时，某些 ROM（实测小米/红米）会认为 host 能力不明，
/// 不承认这次认证，于是无限索要 TOKEN。
///
/// 这里照抄 AOSP `adb/client/adb_client.cpp` 里 kHostFeatures 的内容。
/// CNXN banner。
///
/// **必须与 AOSP 主机的 banner 尽量一致**。实测同一台 Redmi K50：
///   - PC adb 的 banner 长 **286 字节**，CNXN→AUTH→SIGNATURE→CNXN 一轮通过
///   - 我们原来是 232 / 28 字节，手机永远回 TOKEN，认证不过
///
/// 这里逐项对齐 AOSP `adb/client/adb_client.cpp` 的 kHostFeatures。
const HOST_BANNER: &[u8] = b"host::features=cmd,shell_v2,abb,abb_exec,\
remount_shell,track_app,sendrecv_v2,sendrecv_v2_brotli,sendrecv_v2_lz4,\
sendrecv_v2_zstd,sendrecv_v2_dry_run_send,devicetracker_proto_format,\
delayed_ack,openscreen_mdns,devraw,fnv1a_64,libusb\0";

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
    /// 诊断用：上一次处理 TOKEN 时**进入前**的 (sig_sent, pub_sent)。
    /// 固件侧读它打日志，用来判断公钥该发却没发时卡在哪个状态。
    last_token_trace: Option<(bool, bool)>,
    /// 诊断用：手机回的 CNXN 参数 (arg0=version, arg1=maxdata, banner 长度)
    device_cnxn: Option<(u32, u32, usize)>,
    /// 诊断用：最近一次 (token, 签名)，用于和 openssl 逐字节核验
    last_sign_trace: Option<(Vec<u8>, Vec<u8>)>,
    /// 下次收到 TOKEN 时是否应该回「公钥」而不是「签名」。
    ///
    /// AOSP 里这两个动作是**互斥**的：一个 TOKEN 只得到一个 AUTH 响应。
    /// 只有私钥已用尽、需要请用户授权时才置位。
    want_publickey: bool,
    /// 本次连接内已收到多少个 TOKEN（认证轮次）。
    /// 用来判断「手机验签一直不过」，从而改走发公钥的路径。
    token_rounds: u32,
    /// 诊断用：上一条 AUTH_SIGNATURE 报文的真实 encode 输出（前 24 字节头）。
    last_packet_head: Option<Vec<u8>>,
}

impl<'a, S: TokenSigner> AdbHost<'a, S> {
    pub fn new(signer: &'a S, pubkey_blob: &[u8], service: &str) -> Self {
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
            last_token_trace: None,
            device_cnxn: None,
            last_sign_trace: None,
            want_publickey: false,
            token_rounds: 0,
            last_packet_head: None,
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

    /// 诊断用：取走上一次 TOKEN 处理前的状态快照
    pub fn take_token_trace(&mut self) -> Option<(bool, bool)> {
        self.last_token_trace.take()
    }

    /// 诊断用：取走最近一次 (token, 签名)
    pub fn take_sign_trace(&mut self) -> Option<(Vec<u8>, Vec<u8>)> {
        self.last_sign_trace.take()
    }

    /// 诊断用：取走最近一次实发签名报文的前 24 字节头
    pub fn take_packet_head(&mut self) -> Option<Vec<u8>> {
        self.last_packet_head.take()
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
                    // AOSP `daemon/auth.cpp` 的 send_auth_response() 逻辑：
                    //   - 有可用私钥 → 回 AUTH_SIGNATURE（一个，仅此而已）
                    //   - 私钥已用尽 → 回 AUTH_RSAPUBLICKEY（一个）
                    // 两者**互斥**，绝不能在同一个 TOKEN 的响应里既发签名又发公钥。
                    //
                    // 之前写成「先 push 签名，再 push 公钥」，两个包一起发出去，
                    // adbd 会把公钥当成对「下一个 TOKEN」的响应，认证状态机直接
                    // 错乱 —— 表现就是无限索要 TOKEN、每次插入都弹授权框。
                    //
                    // 正确流程（与 PC adb 完全一致）：
                    //   收 TOKEN → 回签名 → 等手机回 CNXN（认证成功，结束）
                    //   若手机又发 TOKEN（说明验签没通过）→ 再回签名
                    //   只有在「明确要发公钥」的那一次，才只发公钥
                    let sig = self.signer.sign(&data)?;
                    self.last_token_trace = Some((self.signature_sent, self.publickey_sent));
                    self.last_sign_trace = Some((data.clone(), sig.clone()));

                    if self.want_publickey {
                        // 这一轮只发公钥，不发签名
                        self.want_publickey = false;
                        self.publickey_sent = true;
                        self.pubkey_just_sent = true;
                        out.push(packet(
                            A_AUTH,
                            AUTH_RSAPUBLICKEY,
                            0,
                            &self.pubkey_payload,
                        ));
                    } else {
                        // 常规情况：只回签名
                        let p = packet(A_AUTH, AUTH_SIGNATURE, 0, &sig);
                        self.last_packet_head = Some(p[..24.min(p.len())].to_vec());
                        out.push(p);
                    }
                    self.signature_sent = true;
                    // 【关键：连续两轮 TOKEN 说明验签没过，下一轮改发公钥】
                    //
                    // 死锁场景：手机不认我们的签名，每收到签名就立刻回一个新
                    // TOKEN。这样 IN 永远成功、永远不超时，固件侧
                    // `pending_publickey()` 的超时分支根本进不去，
                    // 公钥一辈子发不出来，而 adbd 又在等公钥 → 无限循环。
                    //
                    // AOSP 的规则是：私钥继续用；但如果同一连接内已经签过名、
                    // 手机仍在索要 TOKEN，就该走「发公钥请用户授权」这条路。
                    // 这里用 token_rounds 计数实现：第 2 轮 TOKEN 起置位
                    // want_publickey，第 3 轮把公钥发出去。
                    self.token_rounds = self.token_rounds.saturating_add(1);
                    if self.token_rounds >= 2 && !self.publickey_sent {
                        self.want_publickey = true;
                    }
                }

                A_CNXN if self.phase == Phase::WaitCnxn => {
                    // 认证成功，清掉计数
                    self.token_rounds = 0;
                    // 记录手机回的 CNXN 参数，便于排查「为什么还在要求授权」。
                    // adbd 只有在认出我们这把 key 之后才会回 CNXN；
                    // 一直回 TOKEN 说明它没在 adb_keys 里找到匹配项。
                    self.device_cnxn = Some((arg0, arg1, data.len()));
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
