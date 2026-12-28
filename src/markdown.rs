use std::collections::HashMap;

#[derive(Debug, Clone)]
enum Node {
    Element(Element),
    Text(String),
}

#[derive(Debug, Clone)]
struct Element {
    tag: String,
    attrs: HashMap<String, String>,
    children: Vec<Node>,
}

// Assumption: GEMINI-A01 (see docs/ORCA_ASSUMPTIONS.md)
/// Convert Gemini Web response HTML into clean Markdown.
/// Preserves headings, fenced code blocks with language tags, inline code,
/// lists (nested ul/ol), links, GFM tables, blockquotes, and emphasis.
pub fn html_to_markdown(html: &str) -> String {
    let nodes = parse_html(html);
    let mut ctx = RenderCtx::default();
    render_nodes(&nodes, &mut ctx);
    normalize_markdown(&ctx.out)
}

#[derive(Default)]
struct RenderCtx {
    out: String,
    in_pre: bool,
    in_bold: bool,
    in_italic: bool,
    in_strike: bool,
    preserve_leading_space: bool,
    inline_only: bool,
    in_image_media_container: bool,
    in_generated_image_block: bool,
    list_stack: Vec<ListLevel>,
    blockquote_depth: usize,
}

#[derive(Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

#[derive(Clone, Copy)]
struct ListLevel {
    kind: ListKind,
    item_indent_width: usize,
}

fn render_nodes(nodes: &[Node], ctx: &mut RenderCtx) {
    for node in nodes {
        render_node(node, ctx);
    }
}

fn render_node(node: &Node, ctx: &mut RenderCtx) {
    match node {
        Node::Text(t) => {
            let decoded = decode_entities(t);
            if ctx.in_pre {
                ctx.out.push_str(&decoded);
            } else {
                let collapsed = collapse_inline_whitespace(&decoded);
                if collapsed.is_empty() {
                    return;
                }
                if collapsed == " " {
                    if (ctx.out.is_empty() && !ctx.preserve_leading_space)
                        || ctx.out.ends_with('\n')
                        || ctx.out.ends_with(' ')
                    {
                        return;
                    }
                    ctx.out.push(' ');
                } else {
                    if ctx.out.ends_with('\n') && ctx.blockquote_depth > 0 {
                        write_blockquote_prefix(ctx);
                    }
                    if collapsed.starts_with(' ')
                        && ((ctx.out.is_empty() && !ctx.preserve_leading_space)
                            || ctx.out.ends_with('\n')
                            || ctx.out.ends_with(' '))
                    {
                        ctx.out.push_str(collapsed.trim_start_matches(' '));
                    } else {
                        ctx.out.push_str(&collapsed);
                    }
                }
            }
        }
        Node::Element(el) => render_element(el, ctx),
    }
}

fn render_element(el: &Element, ctx: &mut RenderCtx) {
    let tag = el.tag.as_str();

    // Skip non-content elements and Gemini UI chrome buttons (copy buttons, icons, follow-up chips, action bars).
    // Exception: inside a reply image container (`[data-testid="image-media-container"]`, etc.),
    // Gemini 2026 wraps each reply `<img>` in a `<button>`. Unwrap ONLY pure image-wrapper
    // `<button>`s while keeping overlay action buttons (`edit-image-button`, etc.) stripped.
    if tag == "button" {
        if ctx.in_image_media_container
            && !is_overlay_action_button(el)
            && is_pure_image_wrapper_button(el)
        {
            render_descendant_images(el, ctx);
        }
        return;
    }
    if matches!(
        tag,
        "script" | "style" | "noscript" | "svg" | "mat-icon" | "model-thoughts"
    ) {
        return;
    }
    if has_class(el, "code-block-decoration")
        || has_class(el, "buttons")
        || has_class(el, "copy-button")
        || has_class(el, "table-footer")
        || el.attrs.contains_key("data-hide-from-message-actions")
        || el.attrs.contains_key("data-suppress-highlight-to-ask")
        || el.attrs
            .get("data-testid")
            .map(|v| {
                matches!(
                    v.as_str(),
                    "elicitation"
                        | "chat-response-action-bar"
                        | "spark-thinking-steps"
                        | "download-code-button"
                        | "gem-copy-button"
                )
            })
            .unwrap_or(false)
        || el.attrs
            .get("data-stream-block")
            .map(|v| v.contains("FollowUp"))
            .unwrap_or(false)
        || el.attrs.get("aria-hidden").map(|v| v == "true").unwrap_or(false)
    {
        // Note: code-block-decoration and data-suppress-highlight-to-ask are inspected
        // by render_code_block_wrapper directly when handling a code block wrapper.
        return;
    }

    // Gemini 2026 KaTeX / MathML elements: extract clean LaTeX from `data-math` or `<annotation>`
    if let Some(latex_raw) = el.attrs.get("data-math") {
        let latex = decode_entities(latex_raw);
        let trimmed = latex.trim();
        if !trimmed.is_empty() {
            let is_block = is_block_math_element(el);
            emit_math(trimmed, is_block, ctx);
            return;
        }
    }
    if tag == "math" || has_class(el, "katex-display") || has_class(el, "katex") {
        if let Some(latex) = find_math_annotation(el) {
            let is_block = is_block_math_element(el);
            emit_math(&latex, is_block, ctx);
            return;
        }
    }

    // Gemini custom <code-block>, div.code-block, or 2026 [data-testid="code-block"] wrapper
    if tag == "code-block"
        || has_class(el, "code-block")
        || el
            .attrs
            .get("data-testid")
            .map(|v| v == "code-block")
            .unwrap_or(false)
    {
        render_code_block_wrapper(el, ctx);
        return;
    }

    match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = tag[1..].parse::<usize>().unwrap_or(1);
            ensure_blank_line(ctx);
            write_blockquote_prefix(ctx);
            for _ in 0..level {
                ctx.out.push('#');
            }
            ctx.out.push(' ');
            let inner = render_inline_fragment(&el.children);
            ctx.out.push_str(inner.trim());
            ctx.out.push_str("\n\n");
        }
        "p" => {
            if ctx.list_stack.is_empty() {
                ensure_blank_line(ctx);
                write_blockquote_prefix(ctx);
                render_nodes(&el.children, ctx);
                ensure_blank_line(ctx);
            } else {
                // Inside list item: avoid double blank lines for single paragraphs
                let trimmed_before = ctx.out.ends_with("- ")
                    || ctx.out.ends_with(". ")
                    || ctx.out.ends_with('\n');
                if !trimmed_before && !ctx.out.is_empty() {
                    ctx.out.push('\n');
                    write_list_continuation_indent(ctx);
                }
                render_nodes(&el.children, ctx);
            }
        }
        "br" => {
            ctx.out.push('\n');
            if ctx.blockquote_depth > 0 {
                write_blockquote_prefix(ctx);
            } else if !ctx.list_stack.is_empty() {
                write_list_continuation_indent(ctx);
            }
        }
        "hr" => {
            ensure_blank_line(ctx);
            write_blockquote_prefix(ctx);
            ctx.out.push_str("---\n\n");
        }
        "strong" | "b" => {
            if ctx.in_bold {
                render_nodes(&el.children, ctx);
            } else {
                emit_inline_wrapper(&el.children, "**", InlineStyle::Bold, ctx);
            }
        }
        "em" | "i" => {
            if ctx.in_italic {
                render_nodes(&el.children, ctx);
            } else {
                emit_inline_wrapper(&el.children, "*", InlineStyle::Italic, ctx);
            }
        }
        "del" | "s" | "strike" => {
            if ctx.in_strike {
                render_nodes(&el.children, ctx);
            } else {
                emit_inline_wrapper(&el.children, "~~", InlineStyle::Strike, ctx);
            }
        }
        "code" => {
            if ctx.in_pre {
                render_nodes(&el.children, ctx);
            } else {
                let raw = extract_raw_text(&el.children);
                let text = decode_entities(&raw);
                write_inline_code(&text, &mut ctx.out);
            }
        }
        "pre" => {
            let lang = detect_code_language(el).unwrap_or_default();
            let code = extract_pre_code(el);
            write_fenced_code_block(&lang, &code, ctx);
        }
        "a" => {
            let raw_href = el
                .attrs
                .get("href")
                .map(|s| decode_entities(s))
                .unwrap_or_default();
            let href = unwrap_google_wrapped_url(&raw_href);
            let label = render_inline_fragment(&el.children);
            let label_trimmed = label.trim();
            if href.is_empty() {
                ctx.out.push_str(label_trimmed);
            } else if label_trimmed.is_empty() {
                ctx.out.push_str(&format!("<{}>", href));
            } else if href != raw_href && label_trimmed == raw_href.trim() {
                ctx.out.push_str(&format!("[{}]({})", href, href));
            } else {
                ctx.out.push_str(&format!("[{}]({})", label_trimmed, href));
            }
        }
        "blockquote" => {
            ensure_blank_line(ctx);
            ctx.blockquote_depth += 1;
            let mut sub = RenderCtx::default();
            render_nodes(&el.children, &mut sub);
            ctx.blockquote_depth -= 1;
            let inner = normalize_markdown(&sub.out);
            for line in inner.lines() {
                write_blockquote_prefix(ctx);
                if line.is_empty() {
                    ctx.out.push('>');
                } else {
                    ctx.out.push_str("> ");
                    ctx.out.push_str(line);
                }
                ctx.out.push('\n');
            }
            ctx.out.push('\n');
        }
        "ul" => {
            let is_top = ctx.list_stack.is_empty();
            if is_top {
                ensure_blank_line(ctx);
            } else if !ctx.out.ends_with('\n') {
                ctx.out.push('\n');
            }
            ctx.list_stack.push(ListLevel {
                kind: ListKind::Unordered,
                item_indent_width: 2,
            });
            render_nodes(&el.children, ctx);
            ctx.list_stack.pop();
            if is_top {
                ensure_blank_line(ctx);
            }
        }
        "ol" => {
            let is_top = ctx.list_stack.is_empty();
            if is_top {
                ensure_blank_line(ctx);
            } else if !ctx.out.ends_with('\n') {
                ctx.out.push('\n');
            }
            let start = el
                .attrs
                .get("start")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
            ctx.list_stack.push(ListLevel {
                kind: ListKind::Ordered(start),
                item_indent_width: 3,
            });
            render_nodes(&el.children, ctx);
            ctx.list_stack.pop();
            if is_top {
                ensure_blank_line(ctx);
            }
        }
        "li" => {
            if !ctx.out.is_empty() && !ctx.out.ends_with('\n') {
                ctx.out.push('\n');
            }
            let parent_indent: usize = ctx
                .list_stack
                .iter()
                .take(ctx.list_stack.len().saturating_sub(1))
                .map(|lvl| lvl.item_indent_width)
                .sum();
            write_blockquote_prefix(ctx);
            for _ in 0..parent_indent {
                ctx.out.push(' ');
            }
            match ctx.list_stack.last_mut() {
                Some(level) => match &mut level.kind {
                    ListKind::Ordered(n) => {
                        let marker = format!("{}. ", *n);
                        level.item_indent_width = marker.len();
                        ctx.out.push_str(&marker);
                        *n += 1;
                    }
                    ListKind::Unordered => {
                        level.item_indent_width = 2;
                        ctx.out.push_str("- ");
                    }
                },
                None => {
                    ctx.out.push_str("- ");
                }
            }
            render_nodes(&el.children, ctx);
            if !ctx.out.ends_with('\n') {
                ctx.out.push('\n');
            }
        }
        "table" => {
            render_table(el, ctx);
        }
        "img" => {
            render_img_element(el, ctx);
        }
        _ => {
            // Transparent container: div, span, section, message-content, etc.
            let prev_in_img_container = ctx.in_image_media_container;
            let prev_in_generated = ctx.in_generated_image_block;

            let enters_img_container = is_reply_image_media_container(el);
            let enters_generated = is_generated_image_block(el);
            if enters_img_container {
                ctx.in_image_media_container = true;
                if !ctx.inline_only && ctx.list_stack.is_empty() {
                    ensure_blank_line(ctx);
                }
            }
            if enters_generated {
                ctx.in_generated_image_block = true;
            }

            render_nodes(&el.children, ctx);

            ctx.in_image_media_container = prev_in_img_container;
            ctx.in_generated_image_block = prev_in_generated;
        }
    }
}

fn render_code_block_wrapper(el: &Element, ctx: &mut RenderCtx) {
    let mut lang = detect_code_language(el).unwrap_or_default();
    if lang.is_empty() {
        lang = find_decoration_language(el).unwrap_or_default();
    }
    if let Some(pre) = find_first_element(el, "pre") {
        if lang.is_empty() {
            lang = detect_code_language(pre).unwrap_or_default();
        }
        let code = extract_pre_code(pre);
        write_fenced_code_block(&lang, &code, ctx);
    } else if let Some(code_el) = find_first_element(el, "code") {
        if lang.is_empty() {
            lang = detect_code_language(code_el).unwrap_or_default();
        }
        let code = decode_entities(&extract_raw_text(&code_el.children));
        write_fenced_code_block(&lang, &code, ctx);
    } else {
        render_nodes(&el.children, ctx);
    }
}

fn find_decoration_language(el: &Element) -> Option<String> {
    for child in &el.children {
        if let Node::Element(c) = child {
            if has_class(c, "code-block-decoration")
                || has_class(c, "code-header")
                || c.attrs.contains_key("data-suppress-highlight-to-ask")
            {
                for sub in &c.children {
                    if let Node::Element(s) = sub {
                        if matches!(s.tag.as_str(), "span" | "div" | "p") {
                            let text = decode_entities(&extract_raw_text(&s.children))
                                .trim()
                                .to_string();
                            if is_plausible_lang_label(&text) {
                                return Some(text.to_ascii_lowercase());
                            }
                        }
                    } else if let Node::Text(t) = sub {
                        let text = decode_entities(t).trim().to_string();
                        if is_plausible_lang_label(&text) {
                            return Some(text.to_ascii_lowercase());
                        }
                    }
                }
            }
            if c.attrs.get("role").map(|v| v == "region").unwrap_or(false) {
                if let Some(label) = c.attrs.get("aria-label") {
                    let text = decode_entities(label).trim().to_string();
                    if is_plausible_lang_label(&text) {
                        return Some(text.to_ascii_lowercase());
                    }
                }
            }
            if let Some(found) = find_decoration_language(c) {
                return Some(found);
            }
        }
    }
    None
}

fn is_plausible_lang_label(text: &str) -> bool {
    if text.is_empty() || text.len() > 24 {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "copy"
            | "copy code"
            | "copied"
            | "download"
            | "download code"
            | "content_copy"
            | "arrow_circle_down"
            | "复制"
            | "复制代码"
            | "下载"
            | "下载代码"
    ) {
        return false;
    }
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '-' | '_' | '.'))
}

fn is_block_math_element(el: &Element) -> bool {
    if el.tag == "div" || has_class(el, "math-block") || has_class(el, "katex-display") {
        return true;
    }
    if el
        .attrs
        .get("display")
        .map(|d| d.eq_ignore_ascii_case("block"))
        .unwrap_or(false)
    {
        return true;
    }
    if let Some(math_el) = find_first_element(el, "math") {
        if math_el
            .attrs
            .get("display")
            .map(|d| d.eq_ignore_ascii_case("block"))
            .unwrap_or(false)
        {
            return true;
        }
    }
    find_first_element_with_class(el, "katex-display").is_some()
}

fn find_math_annotation(el: &Element) -> Option<String> {
    let mut fallback: Option<String> = None;
    collect_math_annotation(el, &mut fallback)
        .or(fallback)
        .map(|s| decode_entities(&s).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn collect_math_annotation(el: &Element, fallback: &mut Option<String>) -> Option<String> {
    if el.tag == "annotation" {
        let text = extract_raw_text(&el.children);
        if !text.trim().is_empty() {
            let enc = el
                .attrs
                .get("encoding")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if enc.contains("tex") {
                return Some(text);
            }
            if fallback.is_none() {
                *fallback = Some(text);
            }
        }
    }
    for child in &el.children {
        if let Node::Element(c) = child {
            if let Some(found) = collect_math_annotation(c, fallback) {
                return Some(found);
            }
        }
    }
    None
}

fn find_first_element_with_class<'a>(el: &'a Element, class_name: &str) -> Option<&'a Element> {
    for child in &el.children {
        if let Node::Element(c) = child {
            if has_class(c, class_name) {
                return Some(c);
            }
            if let Some(found) = find_first_element_with_class(c, class_name) {
                return Some(found);
            }
        }
    }
    None
}

fn emit_math(latex: &str, is_block: bool, ctx: &mut RenderCtx) {
    if is_block {
        ensure_blank_line(ctx);
        write_blockquote_prefix(ctx);
        ctx.out.push_str("$$\n");
        for line in latex.replace("\r\n", "\n").lines() {
            write_blockquote_prefix(ctx);
            ctx.out.push_str(line);
            ctx.out.push('\n');
        }
        write_blockquote_prefix(ctx);
        ctx.out.push_str("$$\n\n");
    } else {
        if ctx.out.ends_with('\n') && ctx.blockquote_depth > 0 {
            write_blockquote_prefix(ctx);
        }
        ctx.out.push('$');
        ctx.out.push_str(latex);
        ctx.out.push('$');
    }
}

fn detect_code_language(el: &Element) -> Option<String> {
    if let Some(lang) = el
        .attrs
        .get("data-lang")
        .or_else(|| el.attrs.get("data-language"))
    {
        let trimmed = lang.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_ascii_lowercase());
        }
    }
    if let Some(cls) = el.attrs.get("class") {
        for part in cls.split_whitespace() {
            if let Some(rest) = part.strip_prefix("language-") {
                if !rest.is_empty() {
                    return Some(rest.to_ascii_lowercase());
                }
            }
            if let Some(rest) = part.strip_prefix("lang-") {
                if !rest.is_empty() {
                    return Some(rest.to_ascii_lowercase());
                }
            }
        }
    }
    for child in &el.children {
        if let Node::Element(c) = child {
            if c.tag == "code" {
                if let Some(found) = detect_code_language(c) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn extract_pre_code(pre: &Element) -> String {
    let raw = extract_raw_text(&pre.children);
    let decoded = decode_entities(&raw);
    decoded.trim_matches('\r').to_string()
}

fn write_fenced_code_block(lang: &str, code: &str, ctx: &mut RenderCtx) {
    ensure_blank_line(ctx);
    let mut fence_len = 3usize;
    let mut run = 0usize;
    for ch in code.chars() {
        if ch == '`' {
            run += 1;
            if run >= fence_len {
                fence_len = run + 1;
            }
        } else {
            run = 0;
        }
    }
    let fence: String = std::iter::repeat('`').take(fence_len).collect();
    write_blockquote_prefix(ctx);
    ctx.out.push_str(&fence);
    ctx.out.push_str(lang.trim());
    ctx.out.push('\n');
    let trimmed = code.trim_end_matches('\n');
    for line in trimmed.lines() {
        write_blockquote_prefix(ctx);
        ctx.out.push_str(line);
        ctx.out.push('\n');
    }
    write_blockquote_prefix(ctx);
    ctx.out.push_str(&fence);
    ctx.out.push_str("\n\n");
}

fn write_inline_code(code: &str, out: &mut String) {
    let mut max_run = 0usize;
    let mut run = 0usize;
    for ch in code.chars() {
        if ch == '`' {
            run += 1;
            if run > max_run {
                max_run = run;
            }
        } else {
            run = 0;
        }
    }
    let delim: String = std::iter::repeat('`').take(max_run + 1).collect();
    let pad = code.starts_with('`') || code.ends_with('`');
    out.push_str(&delim);
    if pad {
        out.push(' ');
    }
    out.push_str(code);
    if pad {
        out.push(' ');
    }
    out.push_str(&delim);
}

fn render_table(table: &Element, ctx: &mut RenderCtx) {
    let mut rows: Vec<(bool, Vec<String>)> = Vec::new();
    collect_table_rows(table, false, &mut rows);
    if rows.is_empty() {
        return;
    }

    let col_count = rows.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
    if col_count == 0 {
        return;
    }

    ensure_blank_line(ctx);

    let (first_is_header, first_row) = &rows[0];
    let header_cells = pad_row(first_row, col_count);
    write_blockquote_prefix(ctx);
    ctx.out.push_str("| ");
    ctx.out.push_str(&header_cells.join(" | "));
    ctx.out.push_str(" |\n");

    write_blockquote_prefix(ctx);
    ctx.out.push_str("| ");
    ctx.out.push_str(
        &std::iter::repeat("---")
            .take(col_count)
            .collect::<Vec<_>>()
            .join(" | "),
    );
    ctx.out.push_str(" |\n");

    let start_idx = if *first_is_header || rows.len() > 1 { 1 } else { 0 };
    for (_, row) in rows.iter().skip(start_idx) {
        let cells = pad_row(row, col_count);
        write_blockquote_prefix(ctx);
        ctx.out.push_str("| ");
        ctx.out.push_str(&cells.join(" | "));
        ctx.out.push_str(" |\n");
    }
    ctx.out.push('\n');
}

fn pad_row(row: &[String], cols: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(cols);
    for i in 0..cols {
        let cell = row
            .get(i)
            .map(|s| {
                let single_line = s
                    .replace("\r\n", "\n")
                    .split('\n')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                single_line.replace('|', "\\|")
            })
            .unwrap_or_default();
        out.push(cell.trim().to_string());
    }
    out
}

fn collect_table_rows(el: &Element, in_thead: bool, out: &mut Vec<(bool, Vec<String>)>) {
    for child in &el.children {
        if let Node::Element(c) = child {
            match c.tag.as_str() {
                "thead" => collect_table_rows(c, true, out),
                "tbody" | "tfoot" => collect_table_rows(c, false, out),
                "tr" => {
                    let mut cells = Vec::new();
                    let mut has_th = in_thead;
                    for td in &c.children {
                        if let Node::Element(cell) = td {
                            if cell.tag == "th" {
                                has_th = true;
                                cells.push(render_inline_fragment(&cell.children).trim().to_string());
                            } else if cell.tag == "td" {
                                cells.push(render_inline_fragment(&cell.children).trim().to_string());
                            }
                        }
                    }
                    if !cells.is_empty() {
                        out.push((has_th, cells));
                    }
                }
                _ => collect_table_rows(c, in_thead, out),
            }
        }
    }
}

#[derive(Clone, Copy)]
enum InlineStyle {
    Bold,
    Italic,
    Strike,
}

fn is_cjk_or_ascii_punct(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || matches!(
            ch,
            '（' | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '，'
                | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '—'
                | '…'
        )
}

fn emit_inline_wrapper(
    children: &[Node],
    marker: &str,
    style: InlineStyle,
    ctx: &mut RenderCtx,
) {
    let mut sub = RenderCtx {
        preserve_leading_space: true,
        in_bold: ctx.in_bold || matches!(style, InlineStyle::Bold),
        in_italic: ctx.in_italic || matches!(style, InlineStyle::Italic),
        in_strike: ctx.in_strike || matches!(style, InlineStyle::Strike),
        ..Default::default()
    };
    render_nodes(children, &mut sub);
    let inner = sub.out;

    let leading_space = inner.starts_with(char::is_whitespace);
    let trailing_space = inner.ends_with(char::is_whitespace);
    let trimmed = inner.trim();

    if trimmed.is_empty() {
        // Preserve a whitespace-only bold/italic span as a single space between neighbors
        if (leading_space || trailing_space)
            && !ctx.out.is_empty()
            && !ctx.out.ends_with('\n')
            && !ctx.out.ends_with(' ')
        {
            ctx.out.push(' ');
        }
        return;
    }

    if leading_space {
        if !ctx.out.is_empty() && !ctx.out.ends_with(' ') && !ctx.out.ends_with('\n') {
            ctx.out.push(' ');
        }
    } else if ctx.out.ends_with(marker) && !ctx.out.ends_with(&format!("\\{}", marker)) {
        // Merge directly adjacent identical wrappers (e.g. <b>7</b><b>个</b> -> **7个**, never **7****个**)
        let new_len = ctx.out.len() - marker.len();
        ctx.out.truncate(new_len);
        ctx.out.push_str(trimmed);
        ctx.out.push_str(marker);
        if trailing_space {
            ctx.out.push(' ');
        }
        return;
    } else if let (Some(prev), Some(first)) = (ctx.out.chars().last(), trimmed.chars().next()) {
        // CommonMark flanking guard: opening `**` before punctuation must be preceded by whitespace or punctuation
        if is_cjk_or_ascii_punct(first) && !prev.is_whitespace() && !is_cjk_or_ascii_punct(prev) {
            ctx.out.push(' ');
        }
    }

    ctx.out.push_str(marker);
    ctx.out.push_str(trimmed);
    ctx.out.push_str(marker);
    if trailing_space {
        ctx.out.push(' ');
    }
}

fn render_inline_fragment(nodes: &[Node]) -> String {
    let mut sub = RenderCtx {
        preserve_leading_space: true,
        inline_only: true,
        ..Default::default()
    };
    render_nodes(nodes, &mut sub);
    sub.out
}

const MAX_IMAGE_ALT_CHARS: usize = 80;
pub const DEFAULT_GENERATED_IMAGE_ALT: &str = "AI 生成图片";

/// Sanitize an `<img>` `alt` attribute into a concise, single-line Markdown-safe label.
/// - Collapses newlines/tabs/multiple spaces into single spaces and strips Markdown-breaking
///   characters (`[`, `]`, `` ` ``, `\`, `<`, `>`, `|`).
/// - For Gemini `ImageGenerationOutput` (`is_generated == true`), where Gemini embeds ~1,500-char
///   multi-paragraph generation prompts in `img.alt`, uses a concise label (`"AI 生成图片"`)
///   when `alt` is empty, multiline, exceeds 80 chars, or looks like a generation prompt dump.
/// - For web-search / regular images, preserves the concise cleaned `alt`, truncating cleanly
///   to 80 characters if longer.
pub fn sanitize_image_alt(raw_alt: &str, is_generated: bool) -> String {
    let has_newline = raw_alt.contains('\n') || raw_alt.contains('\r');
    let mut cleaned = String::with_capacity(raw_alt.len().min(128));
    let mut prev_space = true;

    for ch in raw_alt.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
            continue;
        }
        if matches!(ch, '[' | ']' | '`' | '\\' | '<' | '>' | '|') {
            continue;
        }
        cleaned.push(ch);
        prev_space = false;
    }
    let cleaned = cleaned.trim();

    if is_generated {
        let lower = cleaned.to_ascii_lowercase();
        let looks_like_prompt_dump = has_newline
            || cleaned.is_empty()
            || cleaned.chars().count() > MAX_IMAGE_ALT_CHARS
            || lower.contains("ai generated")
            || lower.starts_with("in-place edit")
            || lower.starts_with("image of ");
        if looks_like_prompt_dump {
            return DEFAULT_GENERATED_IMAGE_ALT.to_string();
        }
        return cleaned.to_string();
    }

    if cleaned.is_empty() {
        return "Image".to_string();
    }

    truncate_chars_with_ellipsis(cleaned, MAX_IMAGE_ALT_CHARS)
}

fn truncate_chars_with_ellipsis(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    out
}

fn is_reply_image_media_container(el: &Element) -> bool {
    let tid = el
        .attrs
        .get("data-testid")
        .or_else(|| el.attrs.get("data-test-id"))
        .map(String::as_str)
        .unwrap_or("");
    if tid == "image-media-container" {
        return true;
    }
    if matches!(
        el.tag.as_str(),
        "generated-image" | "single-image" | "image-carousel"
    ) {
        return true;
    }
    el.attrs
        .get("data-stream-block")
        .map(|v| {
            v.ends_with("_Image")
                || v.ends_with("_ImageGenerationOutput")
                || v.ends_with("_Carousel")
        })
        .unwrap_or(false)
}

fn is_generated_image_block(el: &Element) -> bool {
    if el.tag == "generated-image" {
        return true;
    }
    if el
        .attrs
        .get("data-testid")
        .or_else(|| el.attrs.get("data-test-id"))
        .map(|v| v == "generated-image")
        .unwrap_or(false)
    {
        return true;
    }
    el.attrs
        .get("data-stream-block")
        .map(|v| v.ends_with("_ImageGenerationOutput"))
        .unwrap_or(false)
}

fn is_overlay_action_button(el: &Element) -> bool {
    let tid = el
        .attrs
        .get("data-test-id")
        .or_else(|| el.attrs.get("data-testid"))
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_default();
    if !tid.is_empty()
        && [
            "edit", "download", "copy", "more", "menu", "share", "delete", "close", "prev",
            "next", "arrow", "action",
        ]
        .iter()
        .any(|kw| tid.contains(kw))
    {
        return true;
    }
    let aria = el
        .attrs
        .get("aria-label")
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_default();
    if !aria.is_empty()
        && [
            "edit image",
            "download",
            "more options",
            "copy",
            "share",
            "delete",
            "编辑",
            "下载",
            "更多",
        ]
        .iter()
        .any(|kw| aria.contains(kw))
    {
        return true;
    }
    false
}

fn is_pure_image_wrapper_button(el: &Element) -> bool {
    let mut has_img = false;
    let mut has_text = false;
    inspect_button_media(&el.children, &mut has_img, &mut has_text);
    has_img && !has_text
}

fn inspect_button_media(nodes: &[Node], has_img: &mut bool, has_text: &mut bool) {
    for node in nodes {
        match node {
            Node::Text(t) => {
                if !decode_entities(t).trim().is_empty() {
                    *has_text = true;
                }
            }
            Node::Element(el) => {
                if matches!(
                    el.tag.as_str(),
                    "script" | "style" | "noscript" | "svg" | "mat-icon"
                ) || el.attrs.get("aria-hidden").map(|v| v == "true").unwrap_or(false)
                {
                    continue;
                }
                if el.tag == "img" {
                    *has_img = true;
                } else {
                    inspect_button_media(&el.children, has_img, has_text);
                }
            }
        }
    }
}

fn render_descendant_images(el: &Element, ctx: &mut RenderCtx) {
    for child in &el.children {
        if let Node::Element(c) = child {
            if c.tag == "img" {
                render_img_element(c, ctx);
            } else if !matches!(
                c.tag.as_str(),
                "script" | "style" | "noscript" | "svg" | "mat-icon" | "button"
            ) {
                render_descendant_images(c, ctx);
            }
        }
    }
}

pub fn is_blocked_unfetched_image_src(src: &str) -> bool {
    let lower = src.trim().to_ascii_lowercase();
    if lower.starts_with("blob:") {
        return true;
    }
    // Google's generated-image URLs strictly require Chrome's authenticated cookies and
    // always return HTTP 403 if emitted raw into Orca Markdown without local caching.
    const COOKIE_GATED_HOSTS: &[&str] = &["lh3.google.com/", "lh3.googleusercontent.com/"];
    const COOKIE_GATED_PREFIXES: &[&str] = &["gg/", "gg-dl/", "rd-gg/", "rd-gg-dl/"];
    for host in COOKIE_GATED_HOSTS {
        if let Some(pos) = lower.find(host) {
            let rest = &lower[pos + host.len()..];
            if COOKIE_GATED_PREFIXES.iter().any(|p| rest.starts_with(p)) {
                return true;
            }
        }
    }
    false
}

fn render_img_element(el: &Element, ctx: &mut RenderCtx) {
    if el
        .attrs
        .get("data-gwa-omit")
        .map(|v| v == "1")
        .unwrap_or(false)
        || el
            .attrs
            .get("data-gwa-loaded")
            .map(|v| v == "0")
            .unwrap_or(false)
    {
        return;
    }

    let src = el
        .attrs
        .get("src")
        .map(|s| decode_entities(s))
        .unwrap_or_default();
    let src = src.trim();
    if src.is_empty() || is_blocked_unfetched_image_src(src) {
        return;
    }

    let raw_alt = el
        .attrs
        .get("alt")
        .map(|s| decode_entities(s))
        .unwrap_or_default();
    let is_generated = ctx.in_generated_image_block
        || el
            .attrs
            .get("data-gwa-generated")
            .map(|v| v == "1")
            .unwrap_or(false);
    let clean_alt = sanitize_image_alt(&raw_alt, is_generated);

    let dest = if src.chars().any(|c| c.is_whitespace() || c == '(' || c == ')') {
        format!("<{}>", src)
    } else {
        src.to_string()
    };

    if ctx.inline_only {
        ctx.out.push_str(&format!("![{}]({})", clean_alt, dest));
    } else if ctx.list_stack.is_empty() {
        ensure_blank_line(ctx);
        write_blockquote_prefix(ctx);
        ctx.out.push_str(&format!("![{}]({})", clean_alt, dest));
        ensure_blank_line(ctx);
    } else {
        if !ctx.out.is_empty() && !ctx.out.ends_with('\n') && !ctx.out.ends_with(' ') {
            ctx.out.push('\n');
            write_list_continuation_indent(ctx);
        }
        ctx.out.push_str(&format!("![{}]({})", clean_alt, dest));
    }
}

fn find_first_element<'a>(el: &'a Element, tag: &str) -> Option<&'a Element> {
    for child in &el.children {
        if let Node::Element(c) = child {
            if c.tag == tag {
                return Some(c);
            }
            if let Some(found) = find_first_element(c, tag) {
                return Some(found);
            }
        }
    }
    None
}

fn extract_raw_text(nodes: &[Node]) -> String {
    let mut out = String::new();
    for node in nodes {
        match node {
            Node::Text(t) => out.push_str(t),
            Node::Element(el) => {
                if el.tag == "br" {
                    out.push('\n');
                } else if !matches!(el.tag.as_str(), "script" | "style" | "button" | "mat-icon") {
                    out.push_str(&extract_raw_text(&el.children));
                }
            }
        }
    }
    out
}

fn has_class(el: &Element, target: &str) -> bool {
    el.attrs
        .get("class")
        .map(|cls| cls.split_whitespace().any(|c| c == target))
        .unwrap_or(false)
}

fn ensure_blank_line(ctx: &mut RenderCtx) {
    if ctx.out.is_empty() {
        return;
    }
    if ctx.out.ends_with("\n\n") {
        return;
    }
    if ctx.out.ends_with('\n') {
        ctx.out.push('\n');
    } else {
        ctx.out.push_str("\n\n");
    }
}

fn write_blockquote_prefix(ctx: &mut RenderCtx) {
    for _ in 0..ctx.blockquote_depth {
        ctx.out.push_str("> ");
    }
}

fn write_list_continuation_indent(ctx: &mut RenderCtx) {
    let total: usize = ctx.list_stack.iter().map(|lvl| lvl.item_indent_width).sum();
    for _ in 0..total {
        ctx.out.push(' ');
    }
}

fn collapse_inline_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

fn normalize_markdown(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut active_fence_len: Option<usize> = None;
    let mut blank_run = 0usize;

    for line in raw.replace("\r\n", "\n").lines() {
        let trimmed_start = line.trim_start();
        let backtick_run = trimmed_start.bytes().take_while(|&b| b == b'`').count();

        if let Some(open_len) = active_fence_len {
            let after_ticks = &trimmed_start[backtick_run..];
            if backtick_run >= open_len && after_ticks.trim().is_empty() {
                active_fence_len = None;
                blank_run = 0;
                out.push_str(line.trim_end());
                out.push('\n');
                continue;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }

        if backtick_run >= 3 {
            let info = &trimmed_start[backtick_run..];
            if !info.contains('`') {
                active_fence_len = Some(backtick_run);
                blank_run = 0;
                out.push_str(line.trim_end());
                out.push('\n');
                continue;
            }
        }

        let cleaned = line.trim_end();
        if cleaned.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(cleaned);
            out.push('\n');
        }
    }

    out.trim().to_string()
}

pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = s[i..].find(';') {
                let entity = &s[i + 1..i + semi_rel];
                if let Some(decoded) = decode_single_entity(entity) {
                    out.push_str(&decoded);
                    i += semi_rel + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" | "#39" | "#x27" | "#X27" => Some("'".to_string()),
        "nbsp" => Some(" ".to_string()),
        "mdash" => Some("—".to_string()),
        "ndash" => Some("–".to_string()),
        "hellip" => Some("…".to_string()),
        _ => {
            if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
            } else if let Some(dec) = entity.strip_prefix('#') {
                dec.parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
            } else {
                None
            }
        }
    }
}

// --- Lightweight, resilient HTML tokenizer & tree builder ---

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn parse_html(input: &str) -> Vec<Node> {
    let mut stack: Vec<Element> = vec![Element {
        tag: "__root__".to_string(),
        attrs: HashMap::new(),
        children: Vec::new(),
    }];

    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'<' {
            // HTML comment
            if input[i..].starts_with("<!--") {
                if let Some(end) = input[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                } else {
                    break;
                }
            }
            // Doctype / processing instruction
            if input[i..].starts_with("<!") || input[i..].starts_with("<?") {
                if let Some(end) = input[i..].find('>') {
                    i += end + 1;
                    continue;
                } else {
                    break;
                }
            }
            // Closing tag
            if input[i..].starts_with("</") {
                if let Some(end_rel) = input[i + 2..].find('>') {
                    let close_tag = input[i + 2..i + 2 + end_rel]
                        .trim()
                        .to_ascii_lowercase();
                    // Pop back to matching tag if found on stack
                    if let Some(pos) = stack.iter().rposition(|el| el.tag == close_tag) {
                        if pos > 0 {
                            while stack.len() > pos {
                                let finished = stack.pop().unwrap();
                                stack.last_mut().unwrap().children.push(Node::Element(finished));
                            }
                        }
                    }
                    i += 2 + end_rel + 1;
                    continue;
                }
            }
            // Opening tag
            if let Some((tag, attrs, self_closing, next_i)) = parse_open_tag(input, i) {
                i = next_i;
                // Raw text elements like script/style
                if matches!(tag.as_str(), "script" | "style") && !self_closing {
                    let close_needle = format!("</{}", tag);
                    let lower_rest = input[i..].to_ascii_lowercase();
                    if let Some(pos) = lower_rest.find(&close_needle) {
                        let after = i + pos + close_needle.len();
                        if let Some(gt) = input[after..].find('>') {
                            i = after + gt + 1;
                        } else {
                            i = len;
                        }
                    } else {
                        i = len;
                    }
                    continue;
                }

                let elem = Element {
                    tag: tag.clone(),
                    attrs,
                    children: Vec::new(),
                };
                if self_closing || is_void_tag(&tag) {
                    stack.last_mut().unwrap().children.push(Node::Element(elem));
                } else {
                    stack.push(elem);
                }
                continue;
            }
        }

        // Plain text until next '<'
        let start = i;
        i += 1;
        while i < len && bytes[i] != b'<' {
            i += 1;
        }
        let text = &input[start..i];
        if !text.is_empty() {
            stack
                .last_mut()
                .unwrap()
                .children
                .push(Node::Text(text.to_string()));
        }
    }

    while stack.len() > 1 {
        let finished = stack.pop().unwrap();
        stack.last_mut().unwrap().children.push(Node::Element(finished));
    }

    stack.pop().map(|r| r.children).unwrap_or_default()
}

fn parse_open_tag(
    input: &str,
    start: usize,
) -> Option<(String, HashMap<String, String>, bool, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = start + 1;

    if i >= len || !(bytes[i].is_ascii_alphabetic()) {
        return None;
    }

    let tag_start = i;
    while i < len
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b':' || bytes[i] == b'_')
    {
        i += 1;
    }
    let tag = input[tag_start..i].to_ascii_lowercase();
    let mut attrs = HashMap::new();
    let mut self_closing = false;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            return None;
        }
        if bytes[i] == b'>' {
            return Some((tag, attrs, self_closing, i + 1));
        }
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'>' {
            self_closing = true;
            return Some((tag, attrs, self_closing, i + 2));
        }

        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let attr_name = input[name_start..i].to_ascii_lowercase();

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut attr_val = String::new();
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                attr_val = input[val_start..i].to_string();
                if i < len {
                    i += 1;
                }
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                attr_val = input[val_start..i].to_string();
            }
        }
        attrs.insert(attr_name, attr_val);
    }

    None
}

// --- Google Search / Redirect URL Unwrapping ---

/// Unwrap Google Search (`/search?q=...`) and Google redirect (`/url?q=...` / `/url?url=...`)
/// wrapper URLs that Gemini Web automatically prepends to non-http(s) Markdown links
/// (such as Orca internal links `item:15`, `orca://...`, `file://...`, `mailto:...`)
/// or nested `http(s)://` URLs.
///
/// Ordinary Google search queries (e.g. `q=rust+tokio`, `q=site:github.com+orca`,
/// `q=item:15+extra+words`, `q=item:abc`) are strictly preserved untouched.
pub fn unwrap_google_wrapped_url(url: &str) -> String {
    let mut current = url.to_string();
    // Bounded to 2 passes to safely unwrap nested `/url?q=https://www.google.com/search?q=item:15`
    // without risking unbounded loops.
    for _ in 0..2 {
        match unwrap_google_wrapped_url_once(&current) {
            Some(unwrapped) if unwrapped != current => current = unwrapped,
            _ => break,
        }
    }
    current
}

fn unwrap_google_wrapped_url_once(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = strip_prefix_ignore_ascii_case(trimmed, "https://")
        .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "http://"))?;

    let slash_pos = rest.find('/')?;
    let host = &rest[..slash_pos];
    if !host.eq_ignore_ascii_case("www.google.com") && !host.eq_ignore_ascii_case("google.com") {
        return None;
    }

    let after_host = &rest[slash_pos..];
    let without_frag = after_host.split('#').next().unwrap_or(after_host);
    let (path, query) = without_frag.split_once('?')?;

    let is_search = match path {
        "/search" => true,
        "/url" => false,
        _ => return None,
    };

    let mut q_val: Option<&str> = None;
    let mut url_val: Option<&str> = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "q" && q_val.is_none() {
                q_val = Some(v);
            } else if !is_search && k == "url" && url_val.is_none() {
                url_val = Some(v);
            }
        }
    }

    let raw_target = q_val
        .filter(|v| !v.is_empty())
        .or_else(|| url_val.filter(|v| !v.is_empty()))?;

    // `/search?q=...` uses application/x-www-form-urlencoded (`+` represents a space separator
    // between search terms), whereas `/url?q=...` / `/url?url=...` carries a redirect target URL
    // where literal `+` in a path should not be turned into whitespace.
    let decoded = percent_decode_query_value(raw_target, is_search)?;

    if is_unwrappable_target_uri(&decoded) {
        Some(decoded)
    } else {
        None
    }
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        let head = &s[..prefix.len()];
        if head.eq_ignore_ascii_case(prefix) {
            return Some(&s[prefix.len()..]);
        }
    }
    None
}

fn percent_decode_query_value(raw: &str, plus_as_space: bool) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_unwrappable_target_uri(s: &str) -> bool {
    if s.is_empty()
        || s.chars().any(char::is_whitespace)
        || s.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return false;
    }

    // 1. Orca internal item links: strictly `item:<digits>`
    if let Some(rest) = strip_prefix_ignore_ascii_case(s, "item:") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }

    // 2. `mailto:<local>@<domain>`
    if let Some(rest) = strip_prefix_ignore_ascii_case(s, "mailto:") {
        let addr = rest.split('?').next().unwrap_or("");
        return addr
            .split_once('@')
            .map(|(local, domain)| !local.is_empty() && !domain.is_empty())
            .unwrap_or(false);
    }

    // 3. Any RFC 3986 scheme with `://` (`http://`, `https://`, `orca://`, `file://`, etc.)
    // Automatically excludes colon-only Google search operators (`site:`, `filetype:`, `inurl:`,
    // `intitle:`, `intext:`, `related:`, `cache:`, `define:`, `info:`, `ext:`, `before:`, `after:`,
    // `stocks:`, `weather:`, etc.) and `site:https://...` (since `:` is not a valid scheme char).
    if let Some((scheme, after)) = s.split_once("://") {
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if !valid_scheme || after.is_empty() {
            return false;
        }
        if (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            && after.starts_with('/')
        {
            return false;
        }
        return true;
    }

    false
}

/// Normalize Google Search / Google redirect wrapper URLs inside Markdown links
/// (`[label](url)` and `<url>`) without touching fenced code blocks or inline code spans.
/// Used for `session/load` history replay so previously saved sessions also emit clean links.
pub fn unwrap_google_links_in_markdown(md: &str) -> String {
    let lower = md.to_ascii_lowercase();
    if !lower.contains("google.com/search") && !lower.contains("google.com/url") {
        return md.to_string();
    }

    let mut out = String::with_capacity(md.len());
    let mut active_fence: Option<(u8, usize)> = None;
    let mut first_line = true;

    for raw_line in md.split('\n') {
        if !first_line {
            out.push('\n');
        }
        first_line = false;

        let (line, has_cr) = match raw_line.strip_suffix('\r') {
            Some(stripped) => (stripped, true),
            None => (raw_line, false),
        };

        let trimmed_start = line.trim_start();
        let fence_byte = trimmed_start.as_bytes().first().copied();
        if let Some((active_ch, active_len)) = active_fence {
            if fence_byte == Some(active_ch) {
                let run = trimmed_start.bytes().take_while(|&b| b == active_ch).count();
                if run >= active_len && trimmed_start[run..].trim().is_empty() {
                    active_fence = None;
                }
            }
            out.push_str(line);
            if has_cr {
                out.push('\r');
            }
            continue;
        } else if matches!(fence_byte, Some(b'`') | Some(b'~')) {
            let ch = fence_byte.unwrap();
            let run = trimmed_start.bytes().take_while(|&b| b == ch).count();
            if run >= 3 && (ch == b'~' || !trimmed_start[run..].contains('`')) {
                active_fence = Some((ch, run));
                out.push_str(line);
                if has_cr {
                    out.push('\r');
                }
                continue;
            }
        }

        unwrap_google_links_in_line(line, &mut out);
        if has_cr {
            out.push('\r');
        }
    }

    out
}

fn unwrap_google_links_in_line(line: &str, out: &mut String) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Skip inline code spans (`...`)
        if bytes[i] == b'`' {
            let start = i;
            let tick_count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += tick_count;
            let mut found_close = false;
            while i < len {
                if bytes[i] == b'`' {
                    let close_count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                    i += close_count;
                    if close_count == tick_count {
                        found_close = true;
                        break;
                    }
                } else {
                    let ch = line[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                }
            }
            if found_close {
                out.push_str(&line[start..i]);
            } else {
                out.push_str(&line[start..start + tick_count]);
                i = start + tick_count;
            }
            continue;
        }

        // Markdown link destination: `](...)`
        if bytes[i] == b']' && i + 1 < len && bytes[i + 1] == b'(' {
            out.push_str("](");
            i += 2;
            let dest_start = i;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                match bytes[i] {
                    b'\\' if i + 1 < len => {
                        if let Some(next_ch) = line[i + 1..].chars().next() {
                            i += 1 + next_ch.len_utf8();
                        } else {
                            i += 1;
                        }
                    }
                    b'(' => {
                        depth += 1;
                        i += 1;
                    }
                    b')' => {
                        depth -= 1;
                        if depth > 0 {
                            i += 1;
                        }
                    }
                    _ => {
                        let ch = line[i..].chars().next().unwrap();
                        i += ch.len_utf8();
                    }
                }
            }
            if depth == 0 {
                let raw_dest = &line[dest_start..i];
                let trimmed_start_len = raw_dest.len() - raw_dest.trim_start().len();
                let leading_ws = &raw_dest[..trimmed_start_len];
                let rest = &raw_dest[trimmed_start_len..];
                if let Some(after_lt) = rest.strip_prefix('<') {
                    if let Some(gt_pos) = after_lt.find('>') {
                        let url_part = &after_lt[..gt_pos];
                        let tail = &after_lt[gt_pos + 1..];
                        let unwrapped = unwrap_google_wrapped_url(url_part);
                        out.push_str(leading_ws);
                        out.push('<');
                        out.push_str(&unwrapped);
                        out.push('>');
                        out.push_str(tail);
                    } else {
                        out.push_str(raw_dest);
                    }
                } else {
                    let split_pos = rest
                        .find(|c: char| c.is_whitespace())
                        .unwrap_or(rest.len());
                    let url_part = &rest[..split_pos];
                    let tail = &rest[split_pos..];
                    let unwrapped = unwrap_google_wrapped_url(url_part);
                    out.push_str(leading_ws);
                    out.push_str(&unwrapped);
                    out.push_str(tail);
                }
                out.push(')');
                i += 1;
            } else {
                out.push_str(&line[dest_start..i]);
            }
            continue;
        }

        // Autolink: `<https://...>` or `<http://...>`
        if bytes[i] == b'<'
            && (strip_prefix_ignore_ascii_case(&line[i + 1..], "https://").is_some()
                || strip_prefix_ignore_ascii_case(&line[i + 1..], "http://").is_some())
        {
            if let Some(gt_rel) = line[i + 1..].find('>') {
                let inner = &line[i + 1..i + 1 + gt_rel];
                if !inner.chars().any(char::is_whitespace) {
                    let unwrapped = unwrap_google_wrapped_url(inner);
                    out.push('<');
                    out.push_str(&unwrapped);
                    out.push('>');
                    i += gt_rel + 2;
                    continue;
                }
            }
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
}
