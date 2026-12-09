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
use embassy_time::{with_timeout, Duration};
use embedded_io_async::Write;
use heapless::String;

use crate::bridge;

/// 请求处理超时。手机执行 `dumpsys` 之类慢命令时可能几秒，
/// 给 20 秒余量；超过就回 504 并丢弃结果。
const REQ_TIMEOUT_SECS: u64 = 20;

#[embassy_executor::task]
pub async fn web_task(stack: Stack<'static>) {
    let rx = mk_rx();
    let tx = mk_tx();
    loop {
        let mut sock = TcpSocket::new(stack, rx, tx);
        sock.set_timeout(Some(Duration::from_secs(30)));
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
            if !bridge::submit(cmd) {
                return send(sock, "429 Too Many Requests", "text/plain", b"(queue full)").await;
            }

            // 等结果。命令是串行的，所以这里收到的就是本条命令的输出。
            match with_timeout(
                Duration::from_secs(REQ_TIMEOUT_SECS),
                bridge::take_result(),
            )
            .await
            {
                Ok(res) => {
                    bridge::CMD_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    send(sock, "200 OK", "text/plain; charset=utf-8", res.as_bytes()).await
                }
                Err(_) => {
                    bridge::LAST_ERROR.store(2, core::sync::atomic::Ordering::Relaxed);
                    send(sock, "504 Gateway Timeout", "text/plain", b"(adb timeout)").await
                }
            }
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

/// 控制台页面。单文件内联，无外部依赖，离线可用。
const INDEX_HTML: &str = include_str!("index.html");
