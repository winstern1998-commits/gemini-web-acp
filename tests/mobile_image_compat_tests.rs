use futures_util::{SinkExt, StreamExt};
use gemini_web_acp::acp::{
    build_media_attachment_tool_call_notification,
    build_media_attachment_tool_call_update_notification, decode_base64, encode_base64,
};
use gemini_web_acp::cdp::CdpConnection;
use gemini_web_acp::config::DeliveryMode;
use gemini_web_acp::gemini_web::{
    build_animated_attachment_title, resolve_reply_images, rewrite_snapshot_reply_images,
    ImageFetchOutcome, DEFAULT_ANIMATED_ATTACHMENT_TITLE,
};
use gemini_web_acp::markdown::html_to_markdown;
use gemini_web_acp::media_cache::{
    is_animated_gif, is_animated_image, is_animated_webp, MediaCache,
    MAX_ANIMATED_ATTACHMENT_BYTES, MAX_STATIC_IMAGE_BYTES, MOBILE_SAFE_ANIMATED_FILE_BYTES,
    MOBILE_SAFE_STATIC_IMAGE_BYTES,
};
use gemini_web_acp::state_machine::{
    CaptureEvent, DomSnapshot, ReplyImageDescriptor, ResponseCaptureMachine, StepOutcome,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn build_webp_container(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"WEBP");
    for (fourcc, payload) in chunks {
        body.extend_from_slice(*fourcc);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn build_gif(version: &[u8; 6], frames: usize, include_netscape_ext: bool, pad_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(version);
    // Logical Screen Descriptor: 1x1, no global color table (packed = 0x00)
    out.extend_from_slice(&[1, 0, 1, 0, 0x00, 0x00, 0x00]);

    if include_netscape_ext {
        // Application Extension: NETSCAPE2.0 (loop forever)
        out.extend_from_slice(&[0x21, 0xFF, 0x0B]);
        out.extend_from_slice(b"NETSCAPE2.0");
        out.extend_from_slice(&[0x03, 0x01, 0x00, 0x00, 0x00]);
    }

    for i in 0..frames {
        // Graphic Control Extension
        out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00]);
        // Image Descriptor: left=0, top=0, w=1, h=1, no LCT
        out.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0x00]);
        // LZW minimum code size
        out.push(0x02);
        // Sub-block data (minimal + optional padding on first frame)
        if i == 0 && pad_bytes > 0 {
            let mut remaining = pad_bytes;
            while remaining > 0 {
                let chunk = remaining.min(255);
                out.push(chunk as u8);
                out.resize(out.len() + chunk, 0x4C);
                remaining -= chunk;
            }
        } else {
            out.extend_from_slice(&[0x02, 0x4C, 0x01]);
        }
        // Block terminator
        out.push(0x00);
    }

    // GIF Trailer
    out.push(0x3B);
    out
}

fn sample_png_with_size(total_bytes: usize) -> Vec<u8> {
    let mut v = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    if total_bytes > v.len() {
        v.resize(total_bytes, 0x5A);
    }
    v
}

// ============================================================================
// 1. Static vs. Animated Image Detection Unit Tests
// ============================================================================

#[test]
fn detects_static_vs_animated_webp_accurately() {
    // Static VP8
    let static_vp8 = build_webp_container(&[(b"VP8 ", &[0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A])]);
    assert!(!is_animated_webp(&static_vp8));
    assert!(!is_animated_image(&static_vp8, "image/webp"));

    // Static VP8L (lossless)
    let static_vp8l = build_webp_container(&[(b"VP8L", &[0x2F, 0x00, 0x00, 0x00, 0x00])]);
    assert!(!is_animated_webp(&static_vp8l));
    assert!(!is_animated_image(&static_vp8l, "image/webp"));

    // Static VP8X with Alpha (0x10) + ICC (0x20), animation bit (0x02) OFF
    let static_vp8x = build_webp_container(&[
        (b"VP8X", &[0x30, 0, 0, 0, 0x10, 0, 0, 0x10, 0, 0]),
        (b"VP8 ", &[0x00, 0x01, 0x02, 0x03]),
    ]);
    assert!(!is_animated_webp(&static_vp8x));
    assert!(!is_animated_image(&static_vp8x, "image/webp"));

    // Animated VP8X with animation bit (0x02) ON + ANIM chunk
    let anim_vp8x = build_webp_container(&[
        (b"VP8X", &[0x12, 0, 0, 0, 0x10, 0, 0, 0x10, 0, 0]),
        (b"ANIM", &[0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00]),
    ]);
    assert!(is_animated_webp(&anim_vp8x));
    assert!(is_animated_image(&anim_vp8x, "image/webp"));

    // Animated via ANIM chunk alone (even if VP8X flag is absent)
    let anim_chunk_only = build_webp_container(&[
        (b"VP8X", &[0x00, 0, 0, 0, 0x10, 0, 0, 0x10, 0, 0]),
        (b"ANIM", &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
    ]);
    assert!(is_animated_webp(&anim_chunk_only));
    assert!(is_animated_image(&anim_chunk_only, "image/webp"));

    // Non-WebP & truncated inputs never panic or false-positive
    assert!(!is_animated_webp(b""));
    assert!(!is_animated_webp(b"RIFF1234WEBP"));
    assert!(!is_animated_webp(&sample_png_with_size(64)));
}

#[test]
fn detects_static_vs_animated_gif_accurately() {
    // 1-frame static GIF87a and GIF89a
    let static_gif87 = build_gif(b"GIF87a", 1, false, 0);
    let static_gif89 = build_gif(b"GIF89a", 1, false, 0);
    let static_gif_with_netscape = build_gif(b"GIF89a", 1, true, 0);
    assert!(!is_animated_gif(&static_gif87));
    assert!(!is_animated_gif(&static_gif89));
    assert!(!is_animated_gif(&static_gif_with_netscape));
    assert!(!is_animated_image(&static_gif89, "image/gif"));

    // Multi-frame animated GIF89a (with and without NETSCAPE2.0)
    let anim_gif_netscape = build_gif(b"GIF89a", 3, true, 0);
    let anim_gif_plain = build_gif(b"GIF89a", 2, false, 0);
    assert!(is_animated_gif(&anim_gif_netscape));
    assert!(is_animated_gif(&anim_gif_plain));
    assert!(is_animated_image(&anim_gif_netscape, "image/gif"));
    assert!(is_animated_image(&anim_gif_plain, ""));

    // GIF with Global Color Table (1 << (0 + 1) = 2 entries = 6 bytes) and 2 frames
    let mut gct_gif = Vec::new();
    gct_gif.extend_from_slice(b"GIF89a");
    gct_gif.extend_from_slice(&[1, 0, 1, 0, 0x80, 0x00, 0x00]); // GCT flag set, size=0 -> 6 bytes
    gct_gif.extend_from_slice(&[0xFF, 0x00, 0x00, 0x00, 0xFF, 0x00]); // 2 RGB entries
    // Frame 1
    gct_gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0x00, 0x02, 0x01, 0x00, 0x00]);
    // Frame 2
    gct_gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0x00, 0x02, 0x01, 0x00, 0x00]);
    gct_gif.push(0x3B);
    assert!(is_animated_gif(&gct_gif));

    // Non-GIF & truncated inputs
    assert!(!is_animated_gif(b""));
    assert!(!is_animated_gif(b"GIF89a"));
    assert!(!is_animated_image(&sample_png_with_size(64), "image/png"));
    assert!(!is_animated_image(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10], "image/jpeg"));
}

#[test]
fn animated_attachment_title_falls_back_cleanly() {
    assert_eq!(
        build_animated_attachment_title("", false),
        DEFAULT_ANIMATED_ATTACHMENT_TITLE
    );
    assert_eq!(
        build_animated_attachment_title("   \n\t ", true),
        DEFAULT_ANIMATED_ATTACHMENT_TITLE
    );
    assert_eq!(
        build_animated_attachment_title("Demo animation [loop]", false),
        "Demo animation loop"
    );
}

// ============================================================================
// 2. Static Image > 2.5 MiB Compression & Fail-Open Integration Tests
// ============================================================================

#[tokio::test]
async fn static_image_over_2_5_mib_compresses_to_mobile_safe_webp_and_emits_file_uri() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    // 2.6 MiB static PNG (> MOBILE_SAFE_STATIC_IMAGE_BYTES)
    let raw_static_png = sample_png_with_size(MOBILE_SAFE_STATIC_IMAGE_BYTES + 120_000);
    let compressed_webp = build_webp_container(&[(b"VP8 ", &[0x30, 0x01, 0x00, 0x9D, 0x01, 0x2A, 0xAA, 0xBB])]);
    assert!(compressed_webp.len() < MOBILE_SAFE_STATIC_IMAGE_BYTES);

    let raw_for_server = raw_static_png.clone();
    let compressed_b64 = encode_base64(&compressed_webp);
    let evaluate_called = Arc::new(Mutex::new(false));
    let evaluate_called_srv = evaluate_called.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let mut sent_eof = false;

        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F-MAIN" } } }),
                "Network.loadNetworkResource" => json!({
                    "resource": {
                        "success": true,
                        "httpStatusCode": 200,
                        "stream": "io-static-big",
                        "headers": { "Content-Type": "image/png" }
                    }
                }),
                "IO.read" => {
                    if !sent_eof {
                        sent_eof = true;
                        json!({
                            "data": encode_base64(&raw_for_server),
                            "base64Encoded": true,
                            "eof": true
                        })
                    } else {
                        json!({ "data": "", "base64Encoded": true, "eof": true })
                    }
                }
                "IO.close" => json!({}),
                "Runtime.evaluate" => {
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    assert!(expr.contains("createImageBitmap"), "expected canvas compression script");
                    assert!(expr.contains("OffscreenCanvas"), "expected OffscreenCanvas in script");
                    assert_eq!(req["params"]["awaitPromise"], true);
                    *evaluate_called_srv.lock().unwrap() = true;
                    json!({
                        "result": {
                            "type": "object",
                            "value": {
                                "mimeType": "image/webp",
                                "base64": compressed_b64,
                                "sizeBytes": compressed_webp.len()
                            }
                        }
                    })
                }
                other => panic!("unexpected CDP method: {}", other),
            };

            ws.send(Message::Text(json!({ "id": id, "result": result }).to_string()))
                .await
                .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let media_cache = MediaCache::new(cache_dir.path());

    let src = "https://lh3.google.com/gg/LARGE_STATIC_ANNOTATED=s0";
    let reply_images = vec![ReplyImageDescriptor {
        src: src.to_string(),
        alt: "Annotated diagram".to_string(),
        is_generated: true,
        complete: true,
        natural_width: 2785,
        natural_height: 1874,
    }];
    let mut main_frame_id = None;
    let mut resolved = HashMap::new();
    let mut emitted_hashes = HashSet::new();
    let (_tx, mut cancel_rx) = watch::channel(false);
    let mut events = Vec::new();

    let (newly_resolved, newly_attached) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &reply_images,
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |ev| events.push(ev),
    )
    .await
    .expect("resolve_reply_images");

    assert_eq!(newly_resolved, 1);
    assert_eq!(newly_attached, 0);
    assert!(events.is_empty(), "static image must not emit tool_call attachment");
    assert!(*evaluate_called.lock().unwrap(), "must invoke Chrome canvas compression");

    let file_uri = match resolved.get(src) {
        Some(ImageFetchOutcome::Cached(uri)) => uri.clone(),
        other => panic!("expected Cached outcome, got {:?}", other),
    };
    assert!(file_uri.starts_with("file:///"));
    assert!(file_uri.ends_with(".webp"), "compressed output must be cached as .webp: {}", file_uri);

    // Verify cached file on disk is <= MOBILE_SAFE_STATIC_IMAGE_BYTES
    let entries: Vec<_> = std::fs::read_dir(media_cache.media_dir())
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    assert_eq!(entries.len(), 1);
    let cached_size = entries[0].metadata().unwrap().len() as usize;
    assert!(cached_size <= MOBILE_SAFE_STATIC_IMAGE_BYTES);

    drop(conn);
    let _ = server_task.await;
}

#[tokio::test]
async fn static_image_compression_failure_fails_open_when_under_8_mib() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    // 2.6 MiB static PNG (between 2.5 MiB and 8 MiB)
    let raw_static_png = sample_png_with_size(MOBILE_SAFE_STATIC_IMAGE_BYTES + 100_000);
    let raw_for_server = raw_static_png.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F-MAIN" } } }),
                "Network.loadNetworkResource" => json!({
                    "resource": {
                        "success": true,
                        "httpStatusCode": 200,
                        "stream": "io-failopen",
                        "headers": { "Content-Type": "image/png" }
                    }
                }),
                "IO.read" => json!({
                    "data": encode_base64(&raw_for_server),
                    "base64Encoded": true,
                    "eof": true
                }),
                "IO.close" => json!({}),
                "Runtime.evaluate" => json!({
                    "result": {
                        "type": "object",
                        "value": { "error": "2D canvas context unavailable" }
                    }
                }),
                other => panic!("unexpected CDP method: {}", other),
            };
            ws.send(Message::Text(json!({ "id": id, "result": result }).to_string()))
                .await
                .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let media_cache = MediaCache::new(cache_dir.path());

    let src = "https://example.com/big-static.png";
    let reply_images = vec![ReplyImageDescriptor {
        src: src.to_string(),
        alt: "Static fallback".to_string(),
        is_generated: false,
        complete: true,
        natural_width: 2000,
        natural_height: 1500,
    }];
    let mut main_frame_id = None;
    let mut resolved = HashMap::new();
    let mut emitted_hashes = HashSet::new();
    let (_tx, mut cancel_rx) = watch::channel(false);

    let (newly_resolved, newly_attached) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &reply_images,
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |_| panic!("fail-open static image must not emit media attachment"),
    )
    .await
    .expect("resolve_reply_images");

    assert_eq!(newly_resolved, 1);
    assert_eq!(newly_attached, 0);
    match resolved.get(src) {
        Some(ImageFetchOutcome::Cached(uri)) => {
            assert!(uri.starts_with("file:///"));
            assert!(uri.ends_with(".png"), "fail-open should preserve original .png: {}", uri);
        }
        other => panic!("expected Cached fail-open outcome, got {:?}", other),
    }

    drop(conn);
    let _ = server_task.await;
}

#[tokio::test]
async fn static_image_over_8_mib_skips_cleanly_if_compression_fails() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    // 8.2 MiB static PNG (> MAX_STATIC_IMAGE_BYTES, <= MAX_ANIMATED_ATTACHMENT_BYTES)
    let raw_static_png = sample_png_with_size(MAX_STATIC_IMAGE_BYTES + 200_000);
    let raw_for_server = raw_static_png.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F-MAIN" } } }),
                "Network.loadNetworkResource" => json!({
                    "resource": {
                        "success": true,
                        "httpStatusCode": 200,
                        "stream": "io-over8m",
                        "headers": { "Content-Type": "image/png" }
                    }
                }),
                "IO.read" => json!({
                    "data": encode_base64(&raw_for_server),
                    "base64Encoded": true,
                    "eof": true
                }),
                "IO.close" => json!({}),
                "Runtime.evaluate" => json!({
                    "result": {
                        "type": "object",
                        "value": { "error": "Unable to compress image" }
                    }
                }),
                other => panic!("unexpected CDP method: {}", other),
            };
            ws.send(Message::Text(json!({ "id": id, "result": result }).to_string()))
                .await
                .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let media_cache = MediaCache::new(cache_dir.path());

    let src = "https://example.com/huge-9m.png";
    let reply_images = vec![ReplyImageDescriptor {
        src: src.to_string(),
        alt: "Huge static".to_string(),
        is_generated: false,
        complete: true,
        natural_width: 4000,
        natural_height: 3000,
    }];
    let mut main_frame_id = None;
    let mut resolved = HashMap::new();
    let mut emitted_hashes = HashSet::new();
    let (_tx, mut cancel_rx) = watch::channel(false);

    let (newly_resolved, newly_attached) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &reply_images,
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |_| panic!("must not emit attachment for static image"),
    )
    .await
    .expect("resolve_reply_images");

    assert_eq!(newly_resolved, 0);
    assert_eq!(newly_attached, 0);
    assert_eq!(resolved.get(src), Some(&ImageFetchOutcome::Failed));

    drop(conn);
    let _ = server_task.await;
}

// ============================================================================
// 3. Animated GIF <= 2.8 MiB vs. > 2.8 MiB (<= 10 MiB) ACP Attachment Tests
// ============================================================================

#[tokio::test]
async fn animated_gif_under_2_8_mib_uses_file_uri_markdown_with_no_tool_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    // Small animated GIF (~1 KiB, well under 2.8 MiB)
    let small_anim_gif = build_gif(b"GIF89a", 3, true, 512);
    assert!(is_animated_gif(&small_anim_gif));
    assert!(small_anim_gif.len() <= MOBILE_SAFE_ANIMATED_FILE_BYTES);
    let gif_for_server = small_anim_gif.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F-MAIN" } } }),
                "Network.loadNetworkResource" => json!({
                    "resource": {
                        "success": true,
                        "httpStatusCode": 200,
                        "stream": "io-small-gif",
                        "headers": { "Content-Type": "image/gif" }
                    }
                }),
                "IO.read" => json!({
                    "data": encode_base64(&gif_for_server),
                    "base64Encoded": true,
                    "eof": true
                }),
                "IO.close" => json!({}),
                other => panic!("unexpected CDP method (must NOT canvas-compress GIF): {}", other),
            };
            ws.send(Message::Text(json!({ "id": id, "result": result }).to_string()))
                .await
                .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let media_cache = MediaCache::new(cache_dir.path());

    let src = "https://example.com/small-anim.gif";
    let reply_images = vec![ReplyImageDescriptor {
        src: src.to_string(),
        alt: "Small spinner".to_string(),
        is_generated: false,
        complete: true,
        natural_width: 320,
        natural_height: 240,
    }];
    let mut main_frame_id = None;
    let mut resolved = HashMap::new();
    let mut emitted_hashes = HashSet::new();
    let (_tx, mut cancel_rx) = watch::channel(false);
    let mut events = Vec::new();

    let (newly_resolved, newly_attached) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &reply_images,
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |ev| events.push(ev),
    )
    .await
    .expect("resolve_reply_images");

    assert_eq!(newly_resolved, 1);
    assert_eq!(newly_attached, 0);
    assert!(events.is_empty(), "small animated GIF must not emit synthetic tool_call");
    match resolved.get(src) {
        Some(ImageFetchOutcome::Cached(uri)) => {
            assert!(uri.starts_with("file:///"));
            assert!(uri.ends_with(".gif"));
        }
        other => panic!("expected Cached outcome, got {:?}", other),
    }

    drop(conn);
    let _ = server_task.await;
}

#[tokio::test]
async fn oversized_animated_gif_emits_deduped_acp_tool_call_attachment_and_omits_file_uri() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    // ~2.9 MiB animated GIF (> MOBILE_SAFE_ANIMATED_FILE_BYTES, <= MAX_ANIMATED_ATTACHMENT_BYTES)
    let large_anim_gif = build_gif(b"GIF89a", 3, true, MOBILE_SAFE_ANIMATED_FILE_BYTES + 120_000);
    assert!(is_animated_gif(&large_anim_gif));
    assert!(large_anim_gif.len() > MOBILE_SAFE_ANIMATED_FILE_BYTES);
    assert!(large_anim_gif.len() <= MAX_ANIMATED_ATTACHMENT_BYTES);
    let gif_for_server = large_anim_gif.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F-MAIN" } } }),
                "Network.loadNetworkResource" => json!({
                    "resource": {
                        "success": true,
                        "httpStatusCode": 200,
                        "stream": "io-big-gif",
                        "headers": { "Content-Type": "image/gif" }
                    }
                }),
                "IO.read" => json!({
                    "data": encode_base64(&gif_for_server),
                    "base64Encoded": true,
                    "eof": true
                }),
                "IO.close" => json!({}),
                other => panic!("unexpected CDP method: {}", other),
            };
            ws.send(Message::Text(json!({ "id": id, "result": result }).to_string()))
                .await
                .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let media_cache = MediaCache::new(cache_dir.path());

    let src1 = "https://lh3.google.com/gg/BIG_ANIM_GIF_1";
    let src2_same_bytes = "https://lh3.google.com/gg/BIG_ANIM_GIF_DUP_URL";
    let desc1 = ReplyImageDescriptor {
        src: src1.to_string(),
        alt: "Spinning showcase".to_string(),
        is_generated: false,
        complete: true,
        natural_width: 800,
        natural_height: 600,
    };
    let desc2 = ReplyImageDescriptor {
        src: src2_same_bytes.to_string(),
        alt: "Duplicate animated GIF".to_string(),
        is_generated: false,
        complete: true,
        natural_width: 800,
        natural_height: 600,
    };

    let mut main_frame_id = None;
    let mut resolved = HashMap::new();
    let mut emitted_hashes = HashSet::new();
    let (_tx, mut cancel_rx) = watch::channel(false);
    let mut events = Vec::new();

    // Poll 1: emits attachment once
    let (r1, a1) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &[desc1.clone()],
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |ev| events.push(ev),
    )
    .await
    .expect("poll 1");
    assert_eq!(r1, 1);
    assert_eq!(a1, 1);
    assert_eq!(events.len(), 1);

    // Poll 2: same URL polled again -> deduplicated by resolved map
    let (r2, a2) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &[desc1.clone()],
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |ev| events.push(ev),
    )
    .await
    .expect("poll 2");
    assert_eq!(r2, 0);
    assert_eq!(a2, 0);
    assert_eq!(events.len(), 1);

    // Poll 3: different URL with identical GIF bytes -> deduplicated by SHA-256!
    let (_r3, _a3) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &[desc2],
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |ev| events.push(ev),
    )
    .await
    .expect("poll 3");
    assert_eq!(events.len(), 1, "identical animated GIF bytes must be emitted at most once per turn");
    assert_eq!(resolved.get(src1), Some(&ImageFetchOutcome::AttachmentEmitted));
    assert_eq!(resolved.get(src2_same_bytes), Some(&ImageFetchOutcome::AttachmentEmitted));

    // Verify exact ACP JSON-RPC tool_call + tool_call_update schema
    let (tool_call_id, title, mime_type, base64_data) = match &events[0] {
        CaptureEvent::MediaAttachment {
            id,
            title,
            mime_type,
            base64_data,
        } => (id.clone(), title.clone(), mime_type.clone(), base64_data.clone()),
        other => panic!("expected MediaAttachment event, got {:?}", other),
    };
    assert_eq!(title, "Spinning showcase");
    assert_eq!(mime_type, "image/gif");
    assert_eq!(decode_base64(&base64_data).expect("valid base64"), large_anim_gif);

    let start_notif = build_media_attachment_tool_call_notification("sess-1", &tool_call_id, &title);
    assert_eq!(start_notif["jsonrpc"], "2.0");
    assert_eq!(start_notif["method"], "session/update");
    assert_eq!(start_notif["params"]["sessionId"], "sess-1");
    assert_eq!(start_notif["params"]["update"]["sessionUpdate"], "tool_call");
    assert_eq!(start_notif["params"]["update"]["toolCallId"], tool_call_id);
    assert_eq!(start_notif["params"]["update"]["title"], "Spinning showcase");
    assert_eq!(start_notif["params"]["update"]["kind"], "fetch");
    assert_eq!(start_notif["params"]["update"]["status"], "in_progress");

    let finish_notif = build_media_attachment_tool_call_update_notification(
        "sess-1",
        &tool_call_id,
        &mime_type,
        &base64_data,
    );
    assert_eq!(finish_notif["jsonrpc"], "2.0");
    assert_eq!(finish_notif["method"], "session/update");
    assert_eq!(finish_notif["params"]["sessionId"], "sess-1");
    assert_eq!(finish_notif["params"]["update"]["sessionUpdate"], "tool_call_update");
    assert_eq!(finish_notif["params"]["update"]["toolCallId"], tool_call_id);
    assert_eq!(finish_notif["params"]["update"]["status"], "completed");
    assert_eq!(finish_notif["params"]["update"]["content"][0]["type"], "content");
    assert_eq!(finish_notif["params"]["update"]["content"][0]["content"]["type"], "image");
    assert_eq!(finish_notif["params"]["update"]["content"][0]["content"]["mimeType"], "image/gif");
    assert_eq!(finish_notif["params"]["update"]["content"][0]["content"]["data"], base64_data);

    // Verify Markdown rewrite omits the Mobile-failing file:/// link while preserving sibling caption
    let block_html = format!(
        r#"<div data-stream-block="assistant_boq_bard_application_ast_Image"><div data-testid="image-media-container"><img alt="Spinning showcase" data-gwa-reply-img="1" data-gwa-loaded="1" src="{}"></div><div dir="ltr">Preserved animation caption</div></div>"#,
        src1
    );
    let mut snap = DomSnapshot {
        response_html: block_html.clone(),
        response_blocks_html: vec![block_html],
        ..Default::default()
    };
    rewrite_snapshot_reply_images(&mut snap, &resolved);
    let md = html_to_markdown(&snap.response_blocks_html[0]);
    assert_eq!(md, "Preserved animation caption");
    assert!(!md.contains("file:///"), "must not emit file:/// link for > 2.8 MiB animated GIF");
    assert!(!md.contains("!["));

    // Verify media/ directory was NOT polluted with the oversized GIF
    assert!(
        !media_cache.media_dir().exists()
            || std::fs::read_dir(media_cache.media_dir()).unwrap().count() == 0,
        "oversized animated GIF delivered via ACP attachment should not be written to media/"
    );

    drop(conn);
    let _ = server_task.await;
}

#[test]
fn state_machine_settles_cleanly_for_attachment_only_turn() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2);
    sm.record_media_attachment_emitted();

    let snap = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        response_blocks_html: vec![
            r#"<div data-stream-block="assistant_boq_bard_application_ast_Image"></div>"#.to_string(),
        ],
        response_blocks_pending_media: vec![false],
        has_pending_media: false,
        ..Default::default()
    };

    assert_eq!(sm.step(&snap), StepOutcome::Continue(vec![]));
    match sm.step(&snap) {
        StepOutcome::Done { full_markdown, .. } => {
            assert_eq!(full_markdown, "");
        }
        other => panic!("expected attachment-only turn to settle Done, got {:?}", other),
    }
}

// ============================================================================
// 4. Image > 10 MiB Hard Cap & Guaranteed CDP IO.close Test
// ============================================================================

#[tokio::test]
async fn image_over_10_mib_is_rejected_without_oom_and_closes_cdp_io_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    let closed = Arc::new(Mutex::new(false));
    let closed_srv = closed.clone();
    let chunk_b64 = encode_base64(&vec![0xBBu8; 256 * 1024]); // 256 KiB per read

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F-MAIN" } } }),
                "Network.loadNetworkResource" => json!({
                    "resource": {
                        "success": true,
                        "httpStatusCode": 200,
                        "stream": "io-over-10m",
                        "headers": { "Content-Type": "image/gif" }
                    }
                }),
                "IO.read" => json!({
                    "data": chunk_b64,
                    "base64Encoded": true,
                    "eof": false
                }),
                "IO.close" => {
                    assert_eq!(req["params"]["handle"], "io-over-10m");
                    *closed_srv.lock().unwrap() = true;
                    json!({})
                }
                other => panic!("unexpected CDP method: {}", other),
            };
            ws.send(Message::Text(json!({ "id": id, "result": result }).to_string()))
                .await
                .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");
    let cache_dir = tempfile::tempdir().expect("tempdir");
    let media_cache = MediaCache::new(cache_dir.path());

    let src = "https://example.com/giant-12mib.gif";
    let reply_images = vec![ReplyImageDescriptor {
        src: src.to_string(),
        alt: "Too huge".to_string(),
        is_generated: false,
        complete: true,
        natural_width: 1920,
        natural_height: 1080,
    }];
    let mut main_frame_id = None;
    let mut resolved = HashMap::new();
    let mut emitted_hashes = HashSet::new();
    let (_tx, mut cancel_rx) = watch::channel(false);

    let (newly_resolved, newly_attached) = resolve_reply_images(
        &mut conn,
        &mut main_frame_id,
        &media_cache,
        &reply_images,
        &mut resolved,
        &mut emitted_hashes,
        &mut cancel_rx,
        |_| panic!("must not emit attachment for > 10 MiB payload"),
    )
    .await
    .expect("resolve_reply_images should fail-open cleanly");

    assert_eq!(newly_resolved, 0);
    assert_eq!(newly_attached, 0);
    assert_eq!(resolved.get(src), Some(&ImageFetchOutcome::Failed));

    drop(conn);
    let _ = server_task.await;
    assert!(
        *closed.lock().unwrap(),
        "IO.close MUST be called when > 10 MiB stream aborts"
    );
}
