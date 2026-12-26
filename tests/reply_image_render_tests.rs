use futures_util::{SinkExt, StreamExt};
use gemini_web_acp::cdp::CdpConnection;
use gemini_web_acp::config::DeliveryMode;
use gemini_web_acp::gemini_web::{
    rewrite_html_img_sources, rewrite_snapshot_reply_images, ImageFetchOutcome,
};
use gemini_web_acp::markdown::{
    html_to_markdown, is_blocked_unfetched_image_src, sanitize_image_alt,
    DEFAULT_GENERATED_IMAGE_ALT,
};
use gemini_web_acp::media_cache::{
    decode_data_image_url, detect_image_extension, path_to_file_uri, sha256_hex, MediaCache,
    MAX_IMAGE_BYTES,
};
use gemini_web_acp::state_machine::{
    CaptureEvent, DomSnapshot, ResponseCaptureMachine, StepOutcome,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn sample_png_bytes(extra: &[u8]) -> Vec<u8> {
    let mut v = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    v.extend_from_slice(extra);
    v
}

fn sample_jpeg_bytes(extra: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.extend_from_slice(extra);
    v
}

fn sample_webp_bytes(extra: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&[0x24, 0x00, 0x00, 0x00]);
    v.extend_from_slice(b"WEBP");
    v.extend_from_slice(extra);
    v
}

fn sample_gif_bytes(extra: &[u8]) -> Vec<u8> {
    let mut v = b"GIF89a".to_vec();
    v.extend_from_slice(extra);
    v
}

fn encode_base64_for_test(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ============================================================================
// 1. DOM / HTML-to-Markdown Tests for All 3 Real Gemini 2026 Image Structures
// ============================================================================

#[test]
fn renders_gemini_2026_single_web_search_image_and_preserves_caption() {
    let html = r#"
        <div data-stream-block="assistant_boq_bard_application_ast_Image" class="x-block">
          <div style="--x-maxWidth: 580px;">
            <div data-testid="image-media-container" class="x-media">
              <button class="x-btn" data-ve-uid="42hnyxeykxw">
                <img alt="PRIME B660M-K D4 官方接口图（右下角 4×SATA）"
                     decoding="async" referrerpolicy="no-referrer"
                     src="file:///C:/cache/media/aaa111.jpg">
              </button>
            </div>
            <div dir="ltr" class="x-caption">PRIME B660M-K D4 官方接口图（右下角 4×SATA）. Source: Manuals.plus</div>
          </div>
        </div>
    "#;
    let md = html_to_markdown(html);
    assert_eq!(
        md,
        "![PRIME B660M-K D4 官方接口图（右下角 4×SATA）](file:///C:/cache/media/aaa111.jpg)\n\n\
         PRIME B660M-K D4 官方接口图（右下角 4×SATA）. Source: Manuals.plus"
    );
}

#[test]
fn renders_gemini_2026_carousel_images_in_order_and_strips_nav_buttons() {
    let html = r#"
        <div data-stream-block="assistant_boq_bard_application_ast_Carousel">
          <button aria-label="Previous slide" data-testid="carousel-prev-button">Prev</button>
          <div role="presentation">
            <div data-id="base-ui-viewport">
              <div><div>
                <div data-testid="image-media-container" style="--x-width: 220px;">
                  <button data-ve-uid="card1">
                    <img alt="SATA 3.0 数据线（需 3 根，接主板）"
                         src="file:///C:/cache/media/card1.jpg">
                  </button>
                </div>
                <div dir="ltr">SATA 3.0 数据线（需 3 根，接主板）. Source: ExampleA</div>
              </div></div>
              <div><div>
                <div data-testid="image-media-container" style="--x-width: 220px;">
                  <button data-ve-uid="card2">
                    <img alt="硬盘背面：窄口接数据线，宽口接电源"
                         src="file:///C:/cache/media/card2.jpg">
                  </button>
                </div>
                <div dir="ltr">硬盘背面：窄口接数据线，宽口接电源. Source: ExampleB</div>
              </div></div>
            </div>
          </div>
          <button aria-label="Next slide" data-testid="carousel-next-button">Next</button>
        </div>
    "#;
    let md = html_to_markdown(html);
    assert!(!md.contains("Prev"), "carousel prev button leaked:\n{}", md);
    assert!(!md.contains("Next"), "carousel next button leaked:\n{}", md);
    assert_eq!(
        md,
        "![SATA 3.0 数据线（需 3 根，接主板）](file:///C:/cache/media/card1.jpg)\n\n\
         SATA 3.0 数据线（需 3 根，接主板）. Source: ExampleA\n\n\
         ![硬盘背面：窄口接数据线，宽口接电源](file:///C:/cache/media/card2.jpg)\n\n\
         硬盘背面：窄口接数据线，宽口接电源. Source: ExampleB"
    );
}

#[test]
fn renders_gemini_2026_image_generation_output_strips_overlay_buttons_and_sanitizes_1500_char_alt() {
    let long_prompt = format!(
        "In-place edit of <IMAGE_0>.\nKeep the original photograph lighting and geometry [strict].\n{}\n, AI generated",
        "Draw clean red callout arrows pointing to SATA ports 1 through 4. ".repeat(25)
    );
    assert!(long_prompt.len() > 1500);

    let html = format!(
        r#"
        <div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput">
          <div style="--x-max: min(100%, 708px);">
            <div data-testid="image-media-container">
              <button data-ve-uid="f1vxkj91kbm">
                <img alt="{alt}"
                     decoding="async" referrerpolicy="no-referrer"
                     src="file:///C:/cache/media/gen999.webp">
              </button>
              <div class="overlay-actions">
                <button aria-label="Edit image" data-test-id="edit-image-button">Edit image</button>
                <button aria-label="Download image" data-testid="download-image-button">Download</button>
                <button aria-label="More options" data-testid="more-options-button">More</button>
              </div>
            </div>
          </div>
        </div>
    "#,
        alt = long_prompt
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    );

    let md = html_to_markdown(&html);
    assert!(!md.contains("Edit image"), "edit button leaked:\n{}", md);
    assert!(!md.contains("Download"), "download button leaked:\n{}", md);
    assert!(!md.contains("More"), "more button leaked:\n{}", md);
    assert!(!md.contains("In-place edit"), "raw prompt alt leaked:\n{}", md);
    assert_eq!(
        md,
        format!(
            "![{}](file:///C:/cache/media/gen999.webp)",
            DEFAULT_GENERATED_IMAGE_ALT
        )
    );
}

#[test]
fn omits_unfetched_cookie_gated_google_url_and_failed_rewrites_while_preserving_caption() {
    // 1. Direct HTML with raw cookie-gated lh3.google.com/gg/... URL MUST NOT leak into Markdown
    let raw_unfetched = r#"
        <div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput">
          <div data-testid="image-media-container">
            <button>
              <img alt="Generated" src="https://lh3.google.com/gg/MOCK_TOKEN_123456=s1151-rw">
            </button>
          </div>
          <div dir="ltr">Caption kept safely</div>
        </div>
    "#;
    let md = html_to_markdown(raw_unfetched);
    assert!(!md.contains("lh3.google.com"), "403 URL leaked:\n{}", md);
    assert!(!md.contains("!["), "broken image tag emitted:\n{}", md);
    assert_eq!(md, "Caption kept safely");

    // 2. Snapshot HTML rewrite handles HTML-escaped `&amp;` in search thumbnail URLs and omits failed URLs
    let url_ok = "https://encrypted-tbn0.gstatic.com/images?q=tbn:ANd9GcTest123&s=10";
    let url_fail = "https://lh3.google.com/gg/ExpiredToken=s1151-rw";
    let block0 = r#"<div data-stream-block="assistant_boq_bard_application_ast_Image"><div data-testid="image-media-container"><img alt="Board [rev 2]" data-gwa-reply-img="1" data-gwa-loaded="1" src="https://encrypted-tbn0.gstatic.com/images?q=tbn:ANd9GcTest123&amp;s=10"></div><div dir="ltr">Caption 1</div></div>"#.to_string();
    let block1 = r#"<div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div data-testid="image-media-container"><img alt="Broken" data-gwa-reply-img="1" data-gwa-generated="1" data-gwa-loaded="1" src="https://lh3.google.com/gg/ExpiredToken=s1151-rw"></div><div dir="ltr">Caption 2</div></div>"#.to_string();

    let mut snap = DomSnapshot {
        response_html: format!("{}{}", block0, block1),
        response_blocks_html: vec![block0, block1],
        ..Default::default()
    };
    let mut resolved = HashMap::new();
    resolved.insert(
        url_ok.to_string(),
        ImageFetchOutcome::Cached("file:///C:/cache/media/ok.jpg".to_string()),
    );
    resolved.insert(url_fail.to_string(), ImageFetchOutcome::Failed);

    rewrite_snapshot_reply_images(&mut snap, &resolved);

    let md0 = html_to_markdown(&snap.response_blocks_html[0]);
    let md1 = html_to_markdown(&snap.response_blocks_html[1]);
    assert_eq!(md0, "![Board rev 2](file:///C:/cache/media/ok.jpg)\n\nCaption 1");
    assert_eq!(md1, "Caption 2");
    assert!(!md1.contains("ExpiredToken"));
    assert!(!md1.contains("!["));
}

#[test]
fn sanitize_image_alt_handles_multiline_brackets_truncation_and_generated_fallback() {
    assert_eq!(
        sanitize_image_alt("Line 1\n  [bracketed]\t`code` | <tag>", false),
        "Line 1 bracketed code tag"
    );
    assert_eq!(sanitize_image_alt("   \n\t ", false), "Image");

    let long_search = "A".repeat(120);
    let cleaned = sanitize_image_alt(&long_search, false);
    assert_eq!(cleaned.chars().count(), 80);
    assert!(cleaned.ends_with('…'));

    assert_eq!(sanitize_image_alt("", true), DEFAULT_GENERATED_IMAGE_ALT);
    assert_eq!(
        sanitize_image_alt("Line 1\nLine 2", true),
        DEFAULT_GENERATED_IMAGE_ALT
    );
    assert_eq!(
        sanitize_image_alt("Short caption", true),
        "Short caption"
    );
}

#[test]
fn rewrite_html_img_sources_handles_single_quotes_and_preserves_other_tags() {
    let html = "<p>Intro</p><img alt='x' src='https://example.com/a.png?k=1&amp;v=2'><p>Outro</p>";
    let mut map = HashMap::new();
    map.insert(
        "https://example.com/a.png?k=1&v=2".to_string(),
        ImageFetchOutcome::Cached("file:///C:/tmp/a.png".to_string()),
    );
    let rewritten = rewrite_html_img_sources(html, &map);
    assert_eq!(
        rewritten,
        "<p>Intro</p><img alt='x' src='file:///C:/tmp/a.png'><p>Outro</p>"
    );
}

// ============================================================================
// 2. MediaCache Tests (SHA-256 Dedup, Magic Bytes, 8 MiB Cap, URI, Pruning)
// ============================================================================

#[test]
fn sha256_matches_official_nist_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn media_cache_detects_magic_bytes_and_rejects_non_images() {
    assert_eq!(detect_image_extension(&sample_png_bytes(b"123"), None), Some("png"));
    assert_eq!(
        detect_image_extension(&sample_jpeg_bytes(b"123"), Some("image/jpeg")),
        Some("jpg")
    );
    assert_eq!(
        detect_image_extension(&sample_webp_bytes(b"VP8 "), Some("image/webp")),
        Some("webp")
    );
    assert_eq!(
        detect_image_extension(&sample_gif_bytes(b"123"), Some("image/gif")),
        Some("gif")
    );
    // Reject HTML 403/login page even if content-type is omitted or misleading
    assert_eq!(
        detect_image_extension(b"<!DOCTYPE html><html>403 Forbidden</html>", Some("text/html")),
        None
    );
    assert_eq!(
        detect_image_extension(b"<html>Login required</html>", None),
        None
    );
    // Reject SVG and explicit text/* content types
    assert_eq!(
        detect_image_extension(&sample_png_bytes(b"x"), Some("text/html; charset=utf-8")),
        None
    );
    assert_eq!(
        detect_image_extension(b"<svg xmlns='http://www.w3.org/2000/svg'></svg>", Some("image/svg+xml")),
        None
    );
}

#[test]
fn media_cache_deduplicates_by_sha256_and_enforces_8mib_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = MediaCache::new(dir.path());

    let webp = sample_webp_bytes(b"hello-gemini-image-payload");
    let first = cache
        .store_image(&webp, Some("image/webp"))
        .expect("store first");
    assert_eq!(first.ext, "webp");
    assert_eq!(first.size_bytes, webp.len());
    assert!(first.path.exists());
    assert!(first.file_uri.starts_with("file:///"));
    assert!(first.file_uri.ends_with(&format!("{}.webp", first.sha256)));

    // Storing identical bytes deduplicates to the exact same file
    let second = cache
        .store_image(&webp, Some("image/webp"))
        .expect("store duplicate");
    assert_eq!(first.path, second.path);
    assert_eq!(first.sha256, second.sha256);

    let count = std::fs::read_dir(cache.media_dir())
        .expect("read_dir")
        .count();
    assert_eq!(count, 1, "expected 1 deduplicated file in media/");

    // Oversized image (> 8 MiB) must be rejected cleanly
    let mut oversized = sample_png_bytes(&[]);
    oversized.resize(MAX_IMAGE_BYTES + 1, 0xAB);
    let err = cache
        .store_image(&oversized, Some("image/png"))
        .expect_err("must reject > 8 MiB");
    assert!(err.contains("8 MiB"), "unexpected error: {}", err);
}

#[test]
fn media_cache_prunes_by_age_and_total_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Age-based pruning: file older than max_age is removed when a new file is stored
    let age_cache = MediaCache::with_limits(dir.path(), Duration::from_secs(60), 10 * 1024 * 1024);
    let old_img = age_cache
        .store_image(&sample_png_bytes(b"old-entry"), Some("image/png"))
        .expect("store old");
    let old_file = std::fs::OpenOptions::new()
        .write(true)
        .open(&old_img.path)
        .expect("open old");
    old_file
        .set_modified(SystemTime::now() - Duration::from_secs(3600))
        .expect("backdate mtime");
    drop(old_file);

    let fresh_img = age_cache
        .store_image(&sample_png_bytes(b"fresh-entry"), Some("image/png"))
        .expect("store fresh");
    assert!(!old_img.path.exists(), "expired image should be pruned");
    assert!(fresh_img.path.exists(), "fresh image must remain");

    // 2. Size-based pruning: oldest files evicted when exceeding max_total_bytes
    let size_dir = tempfile::tempdir().expect("tempdir");
    let size_cache = MediaCache::with_limits(size_dir.path(), Duration::from_secs(3600), 150);

    let img1 = size_cache
        .store_image(&sample_jpeg_bytes(&[1u8; 60]), Some("image/jpeg"))
        .expect("img1");
    let f1 = std::fs::OpenOptions::new().write(true).open(&img1.path).unwrap();
    f1.set_modified(SystemTime::now() - Duration::from_secs(300)).unwrap();
    drop(f1);

    let img2 = size_cache
        .store_image(&sample_jpeg_bytes(&[2u8; 60]), Some("image/jpeg"))
        .expect("img2");
    let f2 = std::fs::OpenOptions::new().write(true).open(&img2.path).unwrap();
    f2.set_modified(SystemTime::now() - Duration::from_secs(120)).unwrap();
    drop(f2);

    // Storing img3 (64 bytes) pushes total to 192 > 150 -> oldest (img1) must be evicted!
    let img3 = size_cache
        .store_image(&sample_jpeg_bytes(&[3u8; 60]), Some("image/jpeg"))
        .expect("img3");

    assert!(!img1.path.exists(), "oldest img1 should be evicted by size cap");
    assert!(img2.path.exists(), "newer img2 should remain");
    assert!(img3.path.exists(), "just-stored img3 must remain");
}

#[test]
fn path_to_file_uri_encodes_windows_spaces_parens_and_non_ascii_cleanly() {
    let win_path = Path::new(r"C:\Users\Alice Smith\AppData\Local\gemini-web-acp\media\abc123.webp");
    assert_eq!(
        path_to_file_uri(win_path),
        "file:///C:/Users/Alice%20Smith/AppData/Local/gemini-web-acp/media/abc123.webp"
    );

    let verbatim_cjk = Path::new(r"\\?\D:\用户 (测试)\#1\img.png");
    assert_eq!(
        path_to_file_uri(verbatim_cjk),
        "file:///D:/%E7%94%A8%E6%88%B7%20%28%E6%B5%8B%E8%AF%95%29/%231/img.png"
    );

    let posix_path = Path::new("/tmp/my folder/photo.jpg");
    assert_eq!(
        path_to_file_uri(posix_path),
        "file:///tmp/my%20folder/photo.jpg"
    );
}

#[test]
fn path_to_file_uri_absolutizes_relative_data_dir_paths() {
    let rel = Path::new("./relative-cache/../relative-cache/media/sample image.webp");
    let uri = path_to_file_uri(rel);
    assert!(uri.starts_with("file:///"), "expected file:/// URI, got {}", uri);
    assert!(
        !uri.contains("/./") && !uri.contains("/../"),
        "relative dot segments were not normalized: {}",
        uri
    );
    assert!(
        uri.ends_with("/relative-cache/media/sample%20image.webp"),
        "unexpected resolved suffix: {}",
        uri
    );
    // Must resolve against cwd (contains an absolute root, e.g. drive letter on Windows)
    let cwd_uri = path_to_file_uri(&std::env::current_dir().expect("cwd"));
    assert!(
        uri.starts_with(&cwd_uri),
        "expected '{}' to start with cwd URI '{}'",
        uri,
        cwd_uri
    );
}

#[test]
fn blocks_all_cookie_gated_google_image_url_variants() {
    for blocked in [
        "https://lh3.google.com/gg/MOCK_1=s1151-rw",
        "https://lh3.googleusercontent.com/gg/MOCK_2=s1151-rw",
        "https://lh3.google.com/gg-dl/MOCK_3=s1024",
        "https://lh3.googleusercontent.com/gg-dl/MOCK_4=s1024",
        "https://lh3.google.com/rd-gg/MOCK_5=s1024",
        "https://lh3.googleusercontent.com/rd-gg/MOCK_6=s1024",
        "https://lh3.google.com/rd-gg-dl/MOCK_7=s1024",
        "https://lh3.googleusercontent.com/rd-gg-dl/MOCK_8=s1024",
        "blob:https://gemini.google.com/00000000-0000-0000-0000-000000000000",
    ] {
        assert!(
            is_blocked_unfetched_image_src(blocked),
            "expected blocked URL: {}",
            blocked
        );
        let html = format!(
            r#"<div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div data-testid="image-media-container"><button><img alt="gen" src="{}"></button></div><div dir="ltr">Safe caption</div></div>"#,
            blocked
        );
        assert_eq!(html_to_markdown(&html), "Safe caption");
    }

    for allowed in [
        "file:///C:/cache/media/abc123.webp",
        "https://encrypted-tbn0.gstatic.com/images?q=tbn:ANd9GcTest&s=10",
        "https://lh3.googleusercontent.com/a/public-asset=s512",
    ] {
        assert!(
            !is_blocked_unfetched_image_src(allowed),
            "expected allowed URL: {}",
            allowed
        );
    }
}

#[test]
fn decode_data_image_url_supports_base64_and_enforces_limits() {
    let png = sample_png_bytes(b"inline-data-url");
    let data_url = format!("data:image/png;base64,{}", encode_base64_for_test(&png));
    let (decoded, mime) = decode_data_image_url(&data_url, MAX_IMAGE_BYTES).expect("decode data url");
    assert_eq!(decoded, png);
    assert_eq!(mime.as_deref(), Some("image/png"));

    // Reject oversized data URL cleanly
    let err = decode_data_image_url(&data_url, 8).expect_err("must reject exceeding max_bytes");
    assert!(err.contains("exceeds"));

    // Reject non-image data URL
    let html_url = format!("data:text/html;base64,{}", encode_base64_for_test(b"<b>hi</b>"));
    assert!(decode_data_image_url(&html_url, MAX_IMAGE_BYTES).is_err());
}

// ============================================================================
// 3. CDP Network.loadNetworkResource + IO.read + Guaranteed IO.close Tests
// ============================================================================

#[tokio::test]
async fn cdp_load_network_resource_reads_chunked_base64_and_closes_handle() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    let payload = sample_webp_bytes(&vec![0x42u8; 512]);
    let payload_for_server = payload.clone();
    let seen_methods: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_server = seen_methods.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        let mut read_idx = 0usize;
        let chunks: Vec<&[u8]> = payload_for_server.chunks(200).collect();

        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap().to_string();
            seen_for_server.lock().unwrap().push(method.clone());

            let result = match method.as_str() {
                "Page.getFrameTree" => json!({
                    "frameTree": { "frame": { "id": "FRAME-MAIN-1" } }
                }),
                "Network.loadNetworkResource" => {
                    assert_eq!(req["params"]["frameId"], "FRAME-MAIN-1");
                    assert_eq!(req["params"]["options"]["includeCredentials"], true);
                    assert_eq!(req["params"]["options"]["disableCache"], false);
                    json!({
                        "resource": {
                            "success": true,
                            "httpStatusCode": 200,
                            "stream": "io-handle-1",
                            "headers": {
                                "Content-Type": "image/webp"
                            }
                        }
                    })
                }
                "IO.read" => {
                    assert_eq!(req["params"]["handle"], "io-handle-1");
                    let chunk = chunks.get(read_idx).copied().unwrap_or(&[]);
                    read_idx += 1;
                    let eof = read_idx >= chunks.len();
                    json!({
                        "data": encode_base64_for_test(chunk),
                        "base64Encoded": true,
                        "eof": eof
                    })
                }
                "IO.close" => {
                    assert_eq!(req["params"]["handle"], "io-handle-1");
                    json!({})
                }
                other => panic!("unexpected CDP method: {}", other),
            };
            ws.send(Message::Text(
                json!({ "id": id, "result": result }).to_string(),
            ))
            .await
            .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");

    let fid = conn.main_frame_id().await.expect("frame id");
    assert_eq!(fid, "FRAME-MAIN-1");

    let loaded = conn
        .load_network_resource(&fid, "https://lh3.google.com/gg/mock=s1151-rw", MAX_IMAGE_BYTES)
        .await
        .expect("load resource");

    assert_eq!(loaded.bytes, payload);
    assert_eq!(loaded.content_type.as_deref(), Some("image/webp"));
    assert_eq!(loaded.http_status, Some(200));

    drop(conn);
    let _ = server_task.await;

    let methods = seen_methods.lock().unwrap().clone();
    assert_eq!(methods.last().map(String::as_str), Some("IO.close"));
}

#[tokio::test]
async fn cdp_load_network_resource_always_closes_handle_when_size_cap_exceeded() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();

    let closed = Arc::new(Mutex::new(false));
    let closed_server = closed.clone();

    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let req: Value = serde_json::from_str(&raw).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let result = match method {
                "Network.loadNetworkResource" => json!({
                    "resource": {
                        "success": true,
                        "httpStatusCode": 200,
                        "stream": "io-oversize",
                        "headers": { "content-type": "image/png" }
                    }
                }),
                "IO.read" => json!({
                    "data": encode_base64_for_test(&[0xAAu8; 64]),
                    "base64Encoded": true,
                    "eof": false
                }),
                "IO.close" => {
                    *closed_server.lock().unwrap() = true;
                    json!({})
                }
                other => panic!("unexpected CDP method: {}", other),
            };
            ws.send(Message::Text(
                json!({ "id": id, "result": result }).to_string(),
            ))
            .await
            .unwrap();
        }
    });

    let ws_url = format!("ws://127.0.0.1:{}/devtools/page/mock", addr.port());
    let mut conn = CdpConnection::connect(&ws_url).await.expect("connect");

    let err = conn
        .load_network_resource("F1", "https://example.com/huge.png", 100)
        .await
        .expect_err("must reject exceeding 100-byte cap");
    assert!(err.contains("limit"), "unexpected error: {}", err);

    drop(conn);
    let _ = server_task.await;
    assert!(*closed.lock().unwrap(), "IO.close MUST be invoked on size-cap abort");
}

// ============================================================================
// 4. State Machine Streaming & Pending Media Timing Tests
// ============================================================================

#[test]
fn state_machine_holds_pending_media_block_and_emits_in_exact_dom_order_once_loaded() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2)
        .with_pending_media_grace_polls(10);

    // Poll 1: Intro ready, ImageGenerationOutput skeleton pending (empty), Outro already arrived!
    // Plan A MUST emit Intro immediately, and HOLD the pending image block AND Outro!
    let p1 = DomSnapshot {
        is_generating: true,
        response_blocks_html: vec![
            "<p>Here is your annotated motherboard:</p>".to_string(),
            r#"<div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div class="spinner"></div></div>"#.to_string(),
            "<p>Check the red arrows on the bottom right.</p>".to_string(),
        ],
        response_blocks_pending_media: vec![false, true, false],
        has_pending_media: true,
        ..Default::default()
    };
    let out1 = sm.step(&p1);
    assert_eq!(
        out1,
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "Here is your annotated motherboard:".to_string()
        )])
    );

    // Poll 2: Text finishes generating, image STILL loading -> MUST NOT settle or emit Outro yet!
    let p2 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        ..p1.clone()
    };
    assert_eq!(sm.step(&p2), StepOutcome::Continue(vec![]));
    assert_eq!(sm.step(&p2), StepOutcome::Continue(vec![]));

    // Poll 3: Image resolves and is cached to file:///... -> pending_media clears!
    let p3 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        response_blocks_html: vec![
            "<p>Here is your annotated motherboard:</p>".to_string(),
            r#"<div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div data-testid="image-media-container"><img alt="In-place edit..., AI generated" data-gwa-reply-img="1" data-gwa-generated="1" data-gwa-loaded="1" src="file:///C:/cache/media/anno.webp"></div></div>"#.to_string(),
            "<p>Check the red arrows on the bottom right.</p>".to_string(),
        ],
        response_blocks_pending_media: vec![false, false, false],
        has_pending_media: false,
        ..Default::default()
    };
    assert_eq!(sm.step(&p3), StepOutcome::Continue(vec![]));
    match sm.step(&p3) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            let mut combined = String::from("Here is your annotated motherboard:");
            for ev in events {
                if let CaptureEvent::MessageChunk(c) = ev {
                    combined.push_str(&c);
                }
            }
            let expected = format!(
                "Here is your annotated motherboard:\n\n![{}](file:///C:/cache/media/anno.webp)\n\nCheck the red arrows on the bottom right.",
                DEFAULT_GENERATED_IMAGE_ALT
            );
            assert_eq!(combined, expected);
            assert_eq!(full_markdown, expected);
        }
        other => panic!("expected Done, got {:?}", other),
    }
}

#[test]
fn state_machine_never_deadlocks_when_pending_image_times_out() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2)
        .with_pending_media_grace_polls(4);

    let stuck = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        response_blocks_html: vec![
            "<p>Intro paragraph</p>".to_string(),
            r#"<div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div data-testid="image-media-container"></div><div dir="ltr">Fallback caption</div></div>"#.to_string(),
        ],
        response_blocks_pending_media: vec![false, true],
        has_pending_media: true,
        ..Default::default()
    };

    // First 3 polls wait within bounded grace (streaming safe prefix on poll 1)
    let first = sm.step(&stuck);
    assert_eq!(
        first,
        StepOutcome::Continue(vec![CaptureEvent::MessageChunk(
            "Intro paragraph".to_string()
        )])
    );
    assert_eq!(sm.step(&stuck), StepOutcome::Continue(vec![]));
    assert_eq!(sm.step(&stuck), StepOutcome::Continue(vec![]));

    // Poll 4 reaches pending_media_grace_polls -> terminates cleanly with caption intact!
    match sm.step(&stuck) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            assert_eq!(
                events,
                vec![CaptureEvent::MessageChunk("\n\nFallback caption".to_string())]
            );
            assert_eq!(full_markdown, "Intro paragraph\n\nFallback caption");
        }
        other => panic!("expected Done after media grace timeout, got {:?}", other),
    }
}

#[test]
fn state_machine_treats_image_only_reply_as_meaningful_content() {
    let mut sm = ResponseCaptureMachine::with_stable_polls(DeliveryMode::Stream, 2)
        .with_pending_media_grace_polls(5);

    // Poll 1: Image-only skeleton still generating -> must stay Continue
    let s1 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(false),
        response_blocks_html: vec![
            r#"<div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div data-testid="image-media-container"></div></div>"#.to_string(),
        ],
        response_blocks_pending_media: vec![true],
        has_pending_media: true,
        ..Default::default()
    };
    assert_eq!(sm.step(&s1), StepOutcome::Continue(vec![]));

    // Poll 2 & 3: Image resolves with ZERO surrounding prose -> emits image cleanly!
    let s2 = DomSnapshot {
        is_generating: false,
        completion_confirmed: Some(true),
        response_blocks_html: vec![
            r#"<div data-stream-block="assistant_boq_bard_application_ast_ImageGenerationOutput"><div data-testid="image-media-container"><img alt="A photorealistic cat, AI generated" data-gwa-reply-img="1" data-gwa-generated="1" data-gwa-loaded="1" src="file:///C:/cache/media/cat.webp"></div></div>"#.to_string(),
        ],
        response_blocks_pending_media: vec![false],
        has_pending_media: false,
        ..Default::default()
    };
    assert_eq!(sm.step(&s2), StepOutcome::Continue(vec![]));
    match sm.step(&s2) {
        StepOutcome::Done {
            events,
            full_markdown,
            ..
        } => {
            let expected = format!("![{}](file:///C:/cache/media/cat.webp)", DEFAULT_GENERATED_IMAGE_ALT);
            assert_eq!(events, vec![CaptureEvent::MessageChunk(expected.clone())]);
            assert_eq!(full_markdown, expected);
        }
        other => panic!("expected Done for image-only reply, got {:?}", other),
    }
}
