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

use crate::bridge;
use crate::println;

#[embassy_executor::task]
pub async fn web_task(stack: Stack<'static>) {
    let rx = mk_rx();
    let tx = mk_tx();
    let mut n: u32 = 0;
    println!("[web] HTTP 服务已启动，监听 0.0.0.0:80");
    loop {
        let mut sock = TcpSocket::new(stack, rx, tx);
        sock.set_timeout(Some(Duration::from_secs(30)));
        // 【必须自己加超时】`TcpSocket::accept()` 内部是一个纯 poll_fn，**没有超时机制**
        // （见 embassy-net tcp.rs:275），设了 set_timeout 也不生效，会一直 Pending。
        // 所以包一层 with_timeout，既能周期打心跳证明任务活着，
        // 又能定期重建 socket 清掉可能卡住的状态。
        match embassy_time::with_timeout(Duration::from_secs(10), sock.accept(80)).await {
            Ok(Ok(())) => {
                n = n.wrapping_add(1);
                println!("[web] #{} 已连接 {:?}", n, sock.remote_endpoint());
                match serve(&mut sock).await {
                    Ok(()) => println!("[web] #{} 响应完成", n),
                    Err(()) => println!("[web] #{} 处理出错（请求不完整或写失败）", n),
                }
            }
            Ok(Err(e)) => {
                println!("[web] accept 错误: {:?}", e);
            }
            Err(_) => {
                // 10 秒没人连，重建 socket 继续等
            }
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

    println!("[web] req {} {} (body {})", method, path, content_len);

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
