//! 极简 Web 控制台：单页 HTML + 两个 JSON 接口，手写 HTTP/1.1 不引框架。
//!
//! 接口：
//!   `GET  /`            控制台页面
//!   `GET  /status`      {"ready":bool,"count":n,"error":n}
//!   `POST /adb`         body 即命令，直接返回执行结果（text/plain）
//!
//! POST 里同步等结果：一次请求走完「提交 → 等 adb 执行 → 回包」，
//! 浏览器侧不用轮询，逻辑最简单。超时 20 秒。

use core::fmt::Write as FmtWrite;

use embassy_net::tcp::TcpSocket;
use embassy_net::Stack;
use embassy_time::Duration;
use embedded_io_async::Write;
use heapless::String;

use crate::adb_wire;
use crate::bridge;
use crate::hotspot;
use crate::wifi_cfg;

#[embassy_executor::task]
/// HTTP 服务入口：单 TcpSocket 串行 accept。
///
/// 试过开并发 worker（各绑 80 端口）来消除「页面并发请求排队超时」，
/// 但板子撑不住：3 个 worker 时链接直接报
/// `stack.x cannot move location counter backwards`（内部 RAM 不够放
/// 多套 rx/tx 缓冲）；2 个时又因为 `StackResources<6>` 槽位紧、
/// 多 socket 抢同一端口，页面反而完全打不开。
///
/// 所以回到单 socket，并发问题从前端解决：页面只发一个 `/hotspot`，
/// 密码、热点状态、检测原始输出全放在这一个响应里。
pub async fn web_task(stack: Stack<'static>) {
    // 缓冲只在循环外取一次：`StaticCell::init` 只能调用一次，
    // 放进 loop 里第二轮就会 panic（static_cell: already initialized）。
    // socket 复用同一块缓冲 —— abort() 之后重新 new 即可，不必再要一份。
    let rx = mk_rx();
    let tx = mk_tx();
    loop {
        let mut sock = TcpSocket::new(stack, rx, tx);
        sock.set_timeout(Some(Duration::from_secs(10)));
        if sock.accept(80).await.is_ok() {
            let _ = serve(&mut sock).await;
        }
        sock.abort();
    }
}

fn mk_rx() -> &'static mut [u8] {
    static CELL: static_cell::StaticCell<[u8; 2048]> = static_cell::StaticCell::new();
    CELL.init([0; 2048])
}

fn mk_tx() -> &'static mut [u8] {
    // 结果可能几千字节，发送缓冲留大一点
    static CELL: static_cell::StaticCell<[u8; 8192]> = static_cell::StaticCell::new();
    CELL.init([0; 8192])
}

async fn serve(sock: &mut TcpSocket<'_>) -> Result<(), ()> {
    let mut head = [0u8; 1024];
    let mut n = 0usize;
    loop {
        if n >= head.len() {
            return Err(());
        }
        let r = sock.read(&mut head[n..]).await.map_err(|_| ())?;
        if r == 0 {
            return Err(());
        }
        n += r;
        if find_head_end(&head[..n]).is_some() {
            break;
        }
    }
    let head_end = find_head_end(&head[..n]).ok_or(())?;

    let req = core::str::from_utf8(&head[..head_end]).map_err(|_| ())?;
    let mut lines = req.lines();
    let first = lines.next().ok_or(())?;
    let mut it = first.split_whitespace();
    let method = it.next().ok_or(())?;
    let path = it.next().ok_or(())?;

    let mut content_len = 0usize;
    for line in lines {
        let low = line.to_ascii_lowercase();
        if let Some(v) = low.strip_prefix("content-length:") {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }

    match (method, path) {
        ("GET", "/") => send_html(sock, INDEX_HTML).await,
        ("POST", "/reauth") => {
            // 用户在手机上点了「取消」后想再弹一次授权框时用。
            // 重置全局公钥标记，下次重新插拔手机就会再发一次公钥。
            adb_wire::session::allow_reprompt_publickey();
            send(
                sock,
                "200 OK",
                "text/plain; charset=utf-8",
                "已重置。请拔插一次手机重新触发授权。".as_bytes(),
            )
            .await
        }
        ("GET", "/status") => {
            let body = status_json();
            send(sock, "200 OK", "application/json", body.as_bytes()).await
        }
        ("GET", "/hotspot") => {
            let body = hotspot_json();
            send(sock, "200 OK", "application/json", body.as_bytes()).await
        }
        ("GET", "/wifipass") => {
            let body = wifipass_json();
            send(sock, "200 OK", "application/json", body.as_bytes()).await
        }
        ("POST", "/wifipass") => {
            // body 里直接放新密码（前端用 text/plain，省掉表单解析）。
            // 密码明文只在板子内存里，不回显给前端。
            let mut body: String<128> = String::new();
            let already = (n - head_end).min(content_len);
            if already > 0 {
                let s = core::str::from_utf8(&head[head_end..head_end + already]).unwrap_or("");
                let _ = body.push_str(s);
            }
            let mut got = already;
            let mut extra = [0u8; 64];
            while got < content_len {
                let want = (content_len - got).min(extra.len());
                let r = sock.read(&mut extra[..want]).await.map_err(|_| ())?;
                if r == 0 {
                    break;
                }
                let s = core::str::from_utf8(&extra[..r]).unwrap_or("");
                let _ = body.push_str(s);
                got += r;
            }
            let pass = body.as_str().trim();
            if let Err(e) = wifi_cfg::validate(pass) {
                return send(sock, "400 Bad Request", "text/plain; charset=utf-8", e.as_bytes())
                    .await;
            }
            wifi_cfg::request_apply(pass);
            send(
                sock,
                "200 OK",
                "text/plain; charset=utf-8",
                "已更新，热点正在重启，请用新密码重连。".as_bytes(),
            )
            .await
        }
        ("POST", path) if path.starts_with("/hotspot") => {
            // 支持的参数：
            //   auto=0|1     自动处理开关（未开时打开通话界面触发自动任务）
            //   kick=1       立刻跑一轮检测（前端「立即检测」用）
            if let Some(v) = grab_param(path, "auto") {
                hotspot::HOTSPOT_AUTO
                    .store(v.as_str() != "0", core::sync::atomic::Ordering::Relaxed);
            }
            // 让监控任务立刻跑一轮，前端不用等 30 秒周期
            hotspot::HOTSPOT_KICK.store(true, core::sync::atomic::Ordering::Release);
            let body = hotspot_json();
            send(sock, "200 OK", "application/json", body.as_bytes()).await
        }
        ("POST", "/adb") => {
            // body 可能已经跟着头一起读进来一部分
            let mut body: String<512> = String::new();
            let already = (n - head_end).min(content_len);
            if already > 0 {
                let s = core::str::from_utf8(&head[head_end..head_end + already]).unwrap_or("");
                let _ = body.push_str(s);
            }
            let mut got = already;
            let mut extra = [0u8; 256];
            while got < content_len {
                let want = (content_len - got).min(extra.len());
                let r = sock.read(&mut extra[..want]).await.map_err(|_| ())?;
                if r == 0 {
                    break;
                }
                let s = core::str::from_utf8(&extra[..r]).unwrap_or("");
                let _ = body.push_str(s);
                got += r;
            }

            let cmd = body.as_str().trim();
            if cmd.is_empty() {
                return send(sock, "400 Bad Request", "text/plain", b"(empty command)").await;
            }
            if !bridge::is_ready() {
                return send(
                    sock,
                    "503 Service Unavailable",
                    "text/plain",
                    b"(adb not ready: phone not connected or unauthorized)",
                )
                .await;
            }
            let id = bridge::submit(cmd);
            if id == 0 {
                return send(sock, "429 Too Many Requests", "text/plain", b"(queue full)").await;
            }

            // **立即返回，不等结果**。
            // 原来这里会同步等 20 秒，导致单任务的 web_task 被占满，
            // 浏览器并发的 /status 轮询全部超时 → 页面显示「板子无响应」。
            //
            // 返回该命令的唯一 id：前端之后用 /result?id=N 精确取自己的结果，
            // 避免拿到上一条命令的残留（错位一格的根因）。
            let mut body: String<64> = String::new();
            let _ = write!(body, "{{\"queued\":true,\"id\":{}}}", id);
            send(sock, "202 Accepted", "application/json", body.as_bytes()).await
        }
        ("GET", path) if path.starts_with("/result") => {
            // 从 /result?id=N 里取出 id
            let id: u32 = path
                .split("id=")
                .nth(1)
                .and_then(|s| s.split('&').next())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let (state, text, cur_id) = bridge::take_result(id);
            let mut body: String<4400> = String::new();
            let _ = write!(body, "{{\"state\":{},\"id\":{},\"text\":\"", state, cur_id);
            push_json_escaped(&mut body, &text);
            let _ = body.push_str("\"}");
            if state == 2 && !text.is_empty() {
                bridge::CMD_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            send(sock, "200 OK", "application/json", body.as_bytes()).await
        }
        _ => send(sock, "404 Not Found", "text/plain", b"not found").await,
    }
}

/// 从 `/xxx?a=1&b=2` 里取出某个参数的值（不做 URL 解码，仅供简单开关用）。
fn grab_param(path: &str, key: &str) -> Option<String<80>> {
    let mut pat: String<24> = String::new();
    let _ = pat.push_str(key);
    let _ = pat.push('=');
    let idx = path.find(pat.as_str())?;
    let rest = &path[idx + pat.len()..];
    let end = rest.find('&').unwrap_or(rest.len());
    let mut out: String<80> = String::new();
    out.push_str(&rest[..end]).ok()?;
    Some(out)
}

/// 热点密码状态。按用户要求**直接回传当前密码明文**，
/// 方便在任何设备上查看后手动连接（页面自己内网使用，权衡后接受）。
/// 同时给出长度和是否仍为默认值。
fn wifipass_json() -> String<1024> {
    let mut pass: wifi_cfg::Pass = wifi_cfg::Pass::new();
    wifi_cfg::current_into(&mut pass);
    let mut s: String<1024> = String::new();
    let _ = write!(s, "{{\"ssid\":\"{}\",\"pass\":\"", wifi_cfg::SSID);
    push_json_escaped_msg(&mut s, pass.as_str());
    let _ = write!(
        s,
        "\",\"len\":{},\"is_default\":{}}}",
        pass.len(),
        !wifi_cfg::CHANGED.load(core::sync::atomic::Ordering::Relaxed)
    );
    s
}

fn status_json() -> String<128> {
    let mut s: String<128> = String::new();
    let _ = write!(
        s,
        "{{\"ready\":{},\"count\":{},\"error\":{}}}",
        bridge::is_ready(),
        bridge::CMD_COUNT.load(core::sync::atomic::Ordering::Relaxed),
        bridge::LAST_ERROR.load(core::sync::atomic::Ordering::Relaxed)
    );
    s
}

/// 热点状态。`on`=是否已开，`auto`=未开时是否自动打开通话界面，
/// `state`=最近动作，`fixed`=自动触发次数，`msg`=简短说明，
/// `ssid`/`pass`=板子自己的热点名与当前密码（给页面直接显示）。
///
/// 密码合进这个响应，而不是单独开一个 `/wifipass` 请求：web_task 是单任务
/// 串行 accept，页面同时发 /status、/hotspot、/wifipass 三个请求时后到的
/// 容易超时，页面上就会显示「读取失败」。
fn hotspot_json() -> String<1024> {
    use core::sync::atomic::Ordering::Relaxed;
    let mut s: String<1024> = String::new();
    let mut msg: String<192> = String::new();
    let mut raw: String<256> = String::new();
    let mut pass: wifi_cfg::Pass = wifi_cfg::Pass::new();
    hotspot::last_message_into(&mut msg);
    hotspot::last_raw_into(&mut raw);
    wifi_cfg::current_into(&mut pass);
    let _ = write!(
        s,
        "{{\"on\":{},\"auto\":{},\"state\":{},\"fixed\":{},\"checks\":{},\
         \"ssid\":\"{}\",\"pass\":\"",
        hotspot::HOTSPOT_ON.load(Relaxed),
        hotspot::HOTSPOT_AUTO.load(Relaxed),
        hotspot::HOTSPOT_STATE.load(Relaxed),
        hotspot::HOTSPOT_FIXED.load(Relaxed),
        hotspot::HOTSPOT_CHECKS.load(Relaxed),
        wifi_cfg::SSID,
    );
    push_json_escaped_msg(&mut s, pass.as_str());
    let _ = s.push_str("\",\"msg\":\"");
    push_json_escaped_msg(&mut s, msg.as_str());
    let _ = s.push_str("\",\"raw\":\"");
    push_json_escaped_msg(&mut s, raw.as_str());
    let _ = s.push_str("\"}");
    s
}

/// 给 hotspot_json 用的转义（长度受限，与结果输出分开）。
fn push_json_escaped_msg(out: &mut String<1024>, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => {
                let _ = out.push_str("\\\"");
            }
            '\\' => {
                let _ = out.push_str("\\\\");
            }
            '\n' | '\r' | '\t' => {
                let _ = out.push(' ');
            }
            c if (c as u32) < 0x20 => {
                let _ = out.push(' ');
            }
            c => {
                let _ = out.push(c);
            }
        }
    }
}

async fn send_html(sock: &mut TcpSocket<'_>, html: &str) -> Result<(), ()> {
    send(sock, "200 OK", "text/html; charset=utf-8", html.as_bytes()).await
}

async fn send(
    sock: &mut TcpSocket<'_>,
    status: &str,
    ctype: &str,
    body: &[u8],
) -> Result<(), ()> {
    let mut hdr: String<256> = String::new();
    let _ = write!(
        hdr,
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        ctype,
        body.len()
    );
    sock.write_all(hdr.as_bytes()).await.map_err(|_| ())?;
    sock.write_all(body).await.map_err(|_| ())?;
    sock.flush().await.map_err(|_| ())?;
    Ok(())
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// 极简 JSON 字符串转义：只处理必须转义的字符，控制字符替换成空格。
fn push_json_escaped(out: &mut String<4400>, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => {
                let _ = out.push_str("\\\"");
            }
            '\\' => {
                let _ = out.push_str("\\\\");
            }
            '\n' => {
                let _ = out.push_str("\\n");
            }
            '\r' => {}
            '\t' => {
                let _ = out.push_str("\\t");
            }
            c if (c as u32) < 0x20 => {
                let _ = out.push(' ');
            }
            c => {
                let _ = out.push(c);
            }
        }
    }
}

/// 控制台页面。单文件内联，无外部依赖，离线可用。
const INDEX_HTML: &str = include_str!("index.html");
