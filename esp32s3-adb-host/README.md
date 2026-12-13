# esp32s3-adb-host

让 **ESP32-S3 自己当 ADB host**：USB OTG 直连安卓手机，在板子上跑完整的 ADB host
协议（CNXN → RSA 认证 → `shell:`），并通过 **自带 WiFi 热点 + 网页控制台**远程执行命令。
全程不经过 PC 上的 `adb`。

与 `esp32s3-adb-proxy` 的区别：那个项目只做 USB bulk ↔ TCP 转发，ADB 协议由 PC 跑；
本项目在 MCU 上自己完成握手与认证。

## 怎么用

1. 板子上电，手机接在板子的 USB（OTG）口上
2. 手机/电脑连热点：**SSID `adb-host`，出厂密码 `12345678`**
3. 浏览器打开 **http://192.168.4.1**
4. 输入 `adb shell` 命令，回车执行；页面还带了型号/分辨率/电量等快捷按钮
5. 默认密码建议进页面点「修改密码」换成自己的
   （8-63 位英文/数字/符号；改完热点立刻重启，手机用新密码重连）

**密码是永久的**：写进 NVS（flash 的 `nvs` 分区），掉电、重启都不丢。

**恢复出厂密码**：开机时**按住 BOOT 键（GPIO0）约 3 秒**，会清掉 NVS 里的密码
并回到 `12345678`。RST 键只做硬件复位、与其他上电无法区分，所以改用 BOOT 键
做长按检测。串口会打印：

```
[wifi] 检测到 BOOT 键按下，等 3 秒确认是否恢复出厂…
[wifi] BOOT 键仍按着 -> 清除 NVS 密码，恢复出厂值
[wifi] 已清除 NVS 密码，恢复出厂值
[wifi] 密码来源=默认 长度=9
```

首次连接手机会弹「允许 USB 调试吗」，勾选「一律允许」；之后免弹窗。

## 实际效果

```
=== ESP32-S3 ADB host + Web 控制台 ===
[wifi] AP 已启动: SSID=adb-host 密码=8 字节（可在 http://192.168.4.1 上修改）
[wifi] 浏览器打开 http://192.168.4.1
[net] link_up=true ip=192.168.4.1/24
[usb] OTG host 已启动，等待手机插入

[adb] -> CNXN 28 字节
[adb] <- AUTH 24 字节            ← 手机要求认证
[adb] <- TOKEN 20 字节           ← 20 字节挑战
[sig]  token=...
[adb] -> AUTH 256 字节（4 包）   ← 回签名
[adb] <- CNXN 24 字节            ← 手机认了这把 key
[adb] -> OPEN data=31 字节       ← shell:getprop ro.product.model
[adb] <- OKAY → WRTE → CLSE
[adb] getprop ro.product.model -> 22041211AC
```

手机型号 **22041211AC**（Redmi）由板子通过 USB 直接读出。

## 结构

```
src/adb_wire.rs     ADB 报文编解码、AOSP 常量、checksum/magic（纯逻辑，与硬件无关）
src/adb_wire/session.rs
                   host 侧认证/命令状态机：CNXN → AUTH → OPEN → WRTE → CLSE
                   支持一条连接上连续执行多条命令（set_service/open_service）

src/main.rs        主流程、ADB 包收发、认证状态推进、WiFi 初始化
src/enumerate.rs   USB 枚举 + 描述符解析 + **USB Hub 端口遍历**
src/usb_host.rs    OTG Host 模式初始化（DWC2 寄存器 / 角色信号）
src/adbkey.rs      RSA-2048 / SHA-1 PKCS#1 v1.5 签名
src/net.rs         WiFi AP + DHCP 服务器
src/web.rs         手写 HTTP/1.1 服务（/ /status /adb）
src/bridge.rs      Web ↔ ADB 的命令/结果队列
src/index.html     控制台页面（内嵌进固件）
keys/              专用 adb 密钥（私钥不入库，仅提交公钥）
tools/gen_key.py   生成密钥并把 PEM 转成固件内嵌的 DER
Cargo.toml         单 crate：ESP32-S3 固件 + 内置 adb_wire 协议模块
```

## Web 接口

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/` | 控制台页面 |
| GET | `/status` | `{"ready":bool,"count":n,"error":n}` |
| POST | `/adb` | body 即 shell 命令，立即返回 `{"queued":true,"id":N}` |
| GET | `/result?id=N` | 取 id=N 那条命令的结果 `{"state":0/1/2,"id":N,"text":"..."}` |
| POST | `/reauth` | 重置公钥发送标记，配合拔插手机重新弹授权框 |

`202` = 已入队；`429` = 队列满；`503` = 手机未连接或未授权。

**为什么 POST 不等结果**：`web_task` 是单任务串行处理连接的。若在 POST 里同步等
ADB（最长 20 秒），这期间浏览器并发的 `/status` 轮询全部超时，页面显示
「板子无响应」，后续命令也全 `NetworkError`。所以改成「入队即返回 + 前端轮询」。

**为什么结果要按 id 匹配**：板子上只有一个结果槽。若只按 `state==2` 判断，
上一条命令遗留的结果会被当成本条的输出，整体错位一格（实测：点「分辨率」
显示上一条的答案）。每条命令入队时分配唯一 id，`take_result(id)` 只在
id 完全匹配时才读走，彻底消除错位。

## 硬件接线

- 板子「UART / COM」口（CH343）接 PC：烧录 + 日志，切 OTG Host 后不会掉
- 板子「USB / OTG」口接手机侧，需要一个 **USB-A 母座**隔断 CC 下拉，
  否则手机看到 5.1k Rd 会自己当主机、角色反转
- 手机侧 VBUS 必须有外部 5V（带供电 hub、或从板子 `5V` 排针供）

## 构建与烧录

```powershell
$env:PATH = "D:\esp32\toolchain\espressif\idf-tools\tools\xtensa-esp-elf\esp-14.2.0_20241119\xtensa-esp-elf\bin;$env:PATH"
cd esp32s3-adb-host
cargo build --release
espflash flash --port COM6 --chip esp32s3 target/xtensa-esp32s3-none-elf/release/esp32s3-adb-host
```

> 整个项目是**一个 crate**：协议层是 `src/adb_wire` 模块，随固件一起编译，
> 没有独立的库和单元测试。改协议逻辑只能靠编译 + 烧录看串口验证。

> `Cargo.lock` 是锁定的，不要删也不要随手 `cargo update`：
> 新版 `esp-rom-sys` 要求 rustc 1.100，而当前 `esp` 工具链是 1.97。

## 密钥

生成专用密钥（**不要**复用 PC 的 `~/.android/adbkey`）：

```powershell
adb keygen keys/adbkey
python tools/gen_key.py    # PEM -> DER，并从私钥派生 adbkey.pub
```

`keys/adbkey` 与 `keys/adbkey.der` 已在 `.gitignore` 中排除。

首次连接手机上会弹「允许 USB 调试吗」，点允许后
`/data/misc/adb/adb_keys` 会记住这把 key，之后自动免弹窗。

## 协议实现要点（踩过的坑）

依据 AOSP `adb/adb.h`、`adb_auth_host.cpp`、`daemon/auth.cpp`、`protocol.txt`：

1. **大 payload 必须按 MPS 分块发送**（最关键的一个坑）。
   驱动的 `write_fifo` 把整个 buffer 一次性灌进 DWC2 TxFIFO 且**不检查剩余空间**。
   本板 `fifo_depth_words: 256`，驱动按 `total/4` 切分，bulk OUT 的 TxFIFO
   只有 64 字 = **256 字节**。公钥 723 字节整包发会静默丢掉后面 467 字节，
   adbd 拿到残缺公钥后既不解析也不弹窗。改成逐 MPS（64B）发送后立刻正常。

2. **签名 256 字节是 MPS 整数倍，必须补 ZLP**。
   否则总线上没有短包，adbd 的 FunctionFS 无法结束这次 request，
   永远收不到完整签名。公钥 723 字节不是整数倍，不需要补。

3. **USB 必须分两段写**：先 24 字节 `amessage` 头，再 payload。
   合并成一个 transfer 时 adbd 会卡在等 payload。

4. **ADB 把 20 字节 TOKEN 直接当 SHA-1 digest，不能再哈希一次**。
   AOSP host 是 `RSA_sign(NID_sha1, token, 20, sig, &len, key)`，adbd 是
   `RSA_verify(NID_sha1, token, 20, sig, 256, rsa)` —— 这两个 API 收到的
   是**已算好的摘要**，只套 DigestInfo 前缀 + PKCS#1 v1.5 填充。
   所以 `adbkey.rs` 必须用 `PrehashSigner::sign_prehash(token)`，
   不能用 `Signer::sign(token)`（后者会先 SHA1(token) 再签）。
   错用 `sign()` 时本地自签自验能过、openssl 验签也 OK，但 adbd 永远验不过，
   表现就是**每次插拔都要点「允许 USB 调试」**。

5. **认证是多轮的**：收到 TOKEN 就用它签名；验签失败设备回**新 TOKEN**，
   必须用新 token **重新签名**（不能复用旧签名）。**一个 TOKEN 只能回一个
   AUTH 包**：要么 `A_AUTH(SIGNATURE)`，要么 `A_AUTH(RSAPUBLICKEY)`，两者互斥
   （AOSP `client/auth.cpp` 的 `send_auth_response()` 是二选一）。同轮既发签名
   又发公钥会让 adbd 把公钥当成对下一个 TOKEN 的应答，token/应答错位。
   私钥用尽后才发公钥，adbd 收到公钥才会弹授权框。
   部分 ROM 验签失败后不主动发新 token，需要在超时后主动补发公钥。

6. **`SET_CONFIGURATION` 后延时 ~100ms 再发第一个 IN**，否则必失败。

7. **不要用 `with_timeout` 取消 `request_in`**：中途取消会把 DWC2 通道留在
   半完成状态，后续 IN 全是 `BadResponse`；必须 drop 通道并重建。

8. **CNXN 的 `A_VERSION` 用 `0x01000001`**（skip checksum）、
   `arg1` 用 1MB，对齐 PC adb 与 Go libadb。

9. **hub 枚举**：复位后必须等 `PORT_ENABLE=1 && PORT_RESET=0`，
   清 `C_PORT_RESET` / `C_PORT_CONNECTION` 变更位并回读确认，
   再留 150ms 给下游设备恢复。

## USB 相关的其他坑

- **USB0 时钟 guard 必须有**，否则寄存器读写全错、设备不识别
- 板子两个 Type-C 口都是 OTG 口，**CC 下拉导致角色反转**，
  手机插上去会被当成 host；必须用 USB-A 母座或带供电 hub 隔断
- **VBUS 只进不出**，手机侧必须外部供电

## WiFi / Web 相关的坑

1. **`WifiController` 必须一直活着**。`esp_radio::wifi::new()` 返回的 controller
   一旦被 drop，射频就停、AP 静默消失（表现为串口说"AP 已启动"但搜不到热点）。
   这里用一个只等待的常驻任务 `wifi_hold_task` 把它钉住。
2. **DHCP 回包必须显式指定源地址**。把 socket 绑在 `0.0.0.0:67` 时 smoltcp 会拿
   绑定地址当源地址，OFFER 的源 IP 变成 `0.0.0.0`，客户端内核当 martian 包丢弃，
   现象是「搜得到 AP、一直转圈连不上」，而抓包看 OFFER 明明发出去了。
   做法：`UdpMetadata.local_address = Some(192.168.4.1)`。
3. **DHCP 回包要 pad 到 300 字节并写全常用 option**（message type / server id /
   lease / subnet / router / dns / broadcast）。手机对缺 subnet mask 的短包静默丢弃。
4. **堆内存不能给太大**。WiFi 静态缓冲吃掉一大块 SRAM 后，`heap_allocator!` 给到
   300KB 会直接链接失败（`stack.x: cannot move location counter backwards`）。
   200KB 是实测能同时扛住「WiFi AP + USB host + RSA 签名 + HTTP」的值。
5. `esp_radio::wifi::event` 需要 `esp-radio` 的 `unstable` feature 才能用。

## 认证 / 热插拔相关的大坑

1. **`adbkey.pub` 和 `adbkey.der` 必须是同一对密钥**。
   这个项目的公钥是手工塞进固件的（`include_bytes!`），一旦和私钥不是一对，
   现象是**手机疯狂回 TOKEN、我们疯狂回签名，永远认证不过**（日志里
   AUTH 循环几十上百次），而且因为手机收到过公钥，看起来像「授权没点」，
   极易误判成手机问题。
   自检方法：从私钥重新派生公钥，覆盖写 `adbkey.pub`（保留 ` user@host` 注释），
   再校验 blob 是 524 字节、首字段 `len_words=64`、`e=65537`：
   ```bash
   adb pubkey keys/adbkey   # "<base64 blob> <user@host>"
   ```
   `tools/gen_key.py` 已经自动做这件事（派生后 assert `len_words=64`、
   `e=65537`，并在 diff 里直接看出 pub 与 der 是否同源）。
   换 key 后一定要**同时**重新导出 der 和 pub，并在手机上
   「撤销 USB 调试授权」一次（旧的公钥还留在 `adb_keys` 里）。

2. **公钥在一次连接内只能发一次，且必须随连接复位**。
   早期为了「别让用户错过弹窗」改成每几轮重发，结果手机屏幕**连环弹授权框**，
   根本点不掉。现在用全局原子标记（`PUBKEY_SENT_GLOBAL`）让 `feed()` 与
   超时补发的 `pending_publickey()` 共享额度，保证同一连接只弹一次；
   `AdbHost::new()`（每次 `run()` 重新枚举）和主循环检测到连接结束时都会复位它。
   曾经写成「整个上电周期只发一次」且从不清零，拔掉再插手机后 adbd 新建
   transport、生成新 token，却再也收不到 `RSAPUBLICKEY`，只能卡在 TOKEN 循环
   或等 1.2s 超时分支补发 —— 这就是「重新插手机就不行」的直接原因。
   需要手动重弹时仍可用 `/reauth` + 拔插手机。

3. **`for pkt in tx.drain(..)` 之后判断 `!tx.is_empty()` 恒为 false**。
   「发完 CNXN 等 100ms」这段延时因此从来没生效过，第一次 bulk IN 会撞上
   端口切换窗口直接 BadResponse。必须先 `let sent = !tx.is_empty();` 再 drain。

4. **插着 hub 时拔手机，`HPRT.conn` 不会变 0**（hub 本身还连着）。
   所以不能只靠 conn 判断「手机拔了」。可靠信号是 **bulk IN 连续失败/超时**，
   `run()` 里用 `in_retry` 和「连续无数据轮数」双重兜底，超限就退回外层重新枚举。
   早期没有这层兜底，AUTH 循环会永远空转，主循环根本没机会发现设备已拔出
   —— 这就是「拔了再插不会自动连接、必须重启板子」的根因。

5. **重新插上手机后，hub 下游端口还停在旧状态**。
   表现为枚举时报 `SET_CONFIGURATION 失败`，反复重试也没用。
   必须显式复位 hub 的下游端口（`revive_all_hub_ports`，盲扫所有端口，
   因为拔插后端口号可能变）。

6. **不要自己改 DWC2 的 `HPRT` 去做端口复位**。
   驱动的 `wait_for_device_event()` 内部已经做了完整流程
   （检测连接 → `bus_reset()` → 等 ENABLED）。手动插一脚会破坏驱动的
   `port_waker`/`port_event` 状态机，现象是「端口 ena=1 但读描述符永远不返回」。
   HPRT 只读用来判断 conn，不要写。

7. **不要用 `with_timeout` 去取消 `wait_for_device_event()`**。
   取消会把驱动登记的 waker 留在表里，反复几次驱动彻底卡死
   （现象：`[net]` 还在打印，`[usb]` 再也不出现任何日志）。

## 已知限制

- 手机反复复位后 adbd 会短暂不稳（`SET_CONFIGURATION` / 描述符读取失败），
  重试几轮或拔插一次可恢复
- `fifo_depth_words` 不能调大：改 1024 会导致枚举阶段直接卡死，
  这块板实测只有 256 可用
- **命令串行执行**：一条 USB 连接上只能同时跑一条 shell，Web 端并发请求会排队
- **没有 TLS / 认证**：Web 控制台是明文的，只有连上热点的人才能访问，
  但请不要把这块板子暴露到不可信网络
- 结果长度上限 4096 字节，`dumpsys` 之类超长输出会被截断
- 还没有实现多路 socket / forward / file sync
