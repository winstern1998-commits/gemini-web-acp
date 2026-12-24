use gemini_web_acp::cdp::{read_http_response, CdpClient};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn cdp_client_handles_keepalive_content_length_without_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Simulate Chrome's DevTools HTTP/1.1 server: sends Content-Length and keeps TCP open!
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 1024];
        let _ = socket.read(&mut req_buf).await.unwrap();

        let body = r#"{"Browser":"Chrome/159.0.0.0","webSocketDebuggerUrl":"ws://127.0.0.1:9223/devtools/browser/test"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=UTF-8\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();

        // Intentionally hold connection open longer than client's 5s timeout if client waited for EOF
        tokio::time::sleep(Duration::from_secs(10)).await;
    });

    let client = CdpClient::new(format!("http://{}", addr));
    let ver = tokio::time::timeout(Duration::from_secs(2), client.version())
        .await
        .expect("should return immediately without waiting for EOF")
        .expect("should parse /json/version");

    assert_eq!(ver.browser, "Chrome/159.0.0.0");
    assert_eq!(
        ver.web_socket_debugger_url,
        "ws://127.0.0.1:9223/devtools/browser/test"
    );

    server.abort();
}

#[tokio::test]
async fn cdp_client_handles_keepalive_chunked_encoding_with_utf8_without_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 1024];
        let _ = socket.read(&mut req_buf).await.unwrap();

        let part1 = r#"[{"id":"tab1","type":"page","title":"Gemini 中文"#;
        let part2 = r#"","url":"https://gemini.google.com/app"}]"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            part1.len(),
            part1,
            part2.len(),
            part2
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();

        // Keep connection open after final 0-length chunk
        tokio::time::sleep(Duration::from_secs(10)).await;
    });

    let client = CdpClient::new(format!("http://{}", addr));
    let targets = tokio::time::timeout(Duration::from_secs(2), client.list_targets())
        .await
        .expect("should finish chunked response without waiting for EOF")
        .expect("should parse /json/list");

    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].id, "tab1");
    assert_eq!(targets[0].title, "Gemini 中文");

    server.abort();
}

#[tokio::test]
async fn read_http_response_handles_close_delimited_and_error_status() {
    let raw = b"HTTP/1.0 404 Not Found\r\nContent-Type: text/plain\r\n\r\nnot here";
    let mut cursor = &raw[..];
    let (status, body) = read_http_response(&mut cursor).await.unwrap();
    assert_eq!(status, 404);
    assert_eq!(body, "not here");
}
