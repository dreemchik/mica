//! MICA 0.2 — минимальный браузерный движок на Rust без WebView2.
//! Конвейер: HTTP -> HTML5 -> упрощённый CSS -> потоковая раскладка -> fontdue + tiny-skia -> winit.
//! v0.2 добавляет: адресную строку, историю, кликабельные ссылки, hover-подсветку.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Instant;

use fontdue::{Font, FontSettings};
use html5ever::tendril::TendrilSink;
use html5ever::{parse_document, ParseOpts};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Window, WindowAttributes, WindowId};

const PAD: i32 = 24;
const HEADER: i32 = 64;
const SIDEBAR: u32 = 200;
const TAB_H: f32 = 36.0;
const NEW_TAB: (f32, f32, f32, f32) = (10.0, 12.0, 180.0, 40.0);

/// Строка вкладки и крестик закрытия в боковой панели.
fn tab_rect(i: usize) -> (f32, f32, f32, f32) {
    (10.0, 64.0 + i as f32 * (TAB_H + 4.0), 180.0, TAB_H)
}

fn close_rect(i: usize) -> (f32, f32, f32, f32) {
    let t = tab_rect(i);
    (t.0 + t.2 - 28.0, t.1 + 6.0, 24.0, 24.0)
}
const ACCENT: [u8; 3] = [182, 154, 255];
const STATUS_H: i32 = 26;

const BTN_BACK: (f32, f32, f32, f32) = (12.0, 12.0, 40.0, 40.0);
const BTN_FWD: (f32, f32, f32, f32) = (56.0, 12.0, 40.0, 40.0);
const BTN_RELOAD: (f32, f32, f32, f32) = (100.0, 12.0, 40.0, 40.0);

fn addr_rect(w: u32) -> (f32, f32, f32, f32) {
    (152.0, 12.0, (w as f32 - 164.0).max(100.0), 40.0)
}

fn in_rect(x: f32, y: f32, r: (f32, f32, f32, f32)) -> bool {
    x >= r.0 && x <= r.0 + r.2 && y >= r.1 && y <= r.1 + r.3
}

// ---------------------------------------------------------------------------
// Загрузка и разбор
// ---------------------------------------------------------------------------

fn normalize_url(input: &str) -> Result<String, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("пустой адрес".into());
    }
    let raw = if s.contains("://") || s.starts_with("file:") || s.starts_with("about:") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let parsed = Url::parse(&raw).map_err(|e| format!("неверный адрес: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed.to_string()),
        other => Err(format!("схема '{other}' пока не поддерживается")),
    }
}

fn fetch(url: &str) -> Result<String, String> {
    let t = Instant::now();
    let body = ureq::get(url)
        .set("User-Agent", "MICA/0.2 (mini rust engine)")
        .call()
        .map_err(|e| format!("ошибка сети: {e}"))?
        .into_string()
        .map_err(|e| format!("кодировка ответа: {e}"))?;
    println!("[fetch] {} байт за {:?}", body.len(), t.elapsed());
    Ok(body)
}

#[derive(Clone, Debug)]
struct Piece {
    text: String,
    tag: String,
    class: Option<String>,
    id: Option<String>,
    inline_style: String,
    href: Option<String>,
    /// Родительские элементы от корня: нужны для наследования и селекторов `div p`.
    ancestors: Vec<Frame>,
}

#[derive(Clone, Debug)]
struct Frame {
    tag: String,
    class: Option<String>,
    id: Option<String>,
    inline_style: String,
    href: Option<String>,
}

fn resolve_href(base: &str, href: &str) -> Option<String> {
    let lower = href.trim().to_lowercase();
    if lower.starts_with("javascript:") || lower.starts_with("mailto:") || lower.starts_with("tel:") {
        return None;
    }
    Url::parse(base)
        .ok()
        .and_then(|b| b.join(href.trim()).ok())
        .map(|u| u.to_string())
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            | "li" | "ul" | "ol" | "section" | "article" | "header" | "footer"
            | "blockquote" | "pre" | "tr" | "table" | "form" | "figure" | "nav"
            | "main" | "aside" | "hr"
    )
}

fn collect(
    node: &Handle,
    pieces: &mut Vec<Piece>,
    css: &mut String,
    stack: &mut Vec<Frame>,
    base: &str,
) {
    match &node.data {
        NodeData::Text { contents } => {
            // Невидимые символы (word joiner, zero-width и т.п.) рисовались квадратиками.
            let text: String = contents
                .borrow()
                .chars()
                .filter(|c| !matches!(c, '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}'))
                .collect();
            if text.trim().is_empty() {
                return;
            }
            if let Some(f) = stack.last() {
                pieces.push(Piece {
                    text,
                    tag: f.tag.clone(),
                    class: f.class.clone(),
                    id: f.id.clone(),
                    inline_style: f.inline_style.clone(),
                    href: f.href.clone(),
                    ancestors: stack[..stack.len() - 1].to_vec(),
                });
            }
        }
        NodeData::Element { name, attrs, .. } => {
            let tag = name.local.to_string();
            if matches!(tag.as_str(), "script" | "noscript" | "svg" | "iframe") {
                return;
            }
            if tag == "head" {
                for child in node.children.borrow().iter() {
                    if let NodeData::Element { name, .. } = &child.data {
                        if name.local.to_string() == "style" {
                            collect(child, pieces, css, stack, base);
                        }
                    }
                }
                return;
            }
            let a = attrs.borrow();
            let get = |key: &str| {
                a.iter()
                    .find(|attr| attr.name.local.to_string() == key)
                    .map(|attr| attr.value.to_string())
            };
            let class = get("class");
            let id = get("id");
            let inline_style = get("style").unwrap_or_default();

            if tag == "style" {
                for child in node.children.borrow().iter() {
                    if let NodeData::Text { contents } = &child.data {
                        css.push_str(&contents.borrow());
                        css.push('\n');
                    }
                }
                return;
            }
            let css_hidden = inline_style.replace(' ', "").to_lowercase().contains("display:none");
            if css_hidden || get("hidden").is_some() {
                return;
            }
            if tag == "br" || tag == "hr" {
                pieces.push(Piece {
                    text: "\n".into(),
                    tag: tag.clone(),
                    class,
                    id,
                    inline_style,
                    href: None,
                    ancestors: stack.clone(),
                });
                return;
            }

            let href = if tag == "a" {
                get("href").and_then(|h| resolve_href(base, &h))
            } else {
                stack.last().and_then(|f| f.href.clone())
            };
            stack.push(Frame { tag, class, id, inline_style, href });
            for child in node.children.borrow().iter() {
                collect(child, pieces, css, stack, base);
            }
            stack.pop();
        }
        _ => {
            for child in node.children.borrow().iter() {
                collect(child, pieces, css, stack, base);
            }
        }
    }
}

fn find_title(node: &Handle) -> Option<String> {
    if let NodeData::Element { name, .. } = &node.data {
        match &*name.local {
            "svg" => return None,
            "title" => {
                let mut text = String::new();
                for child in node.children.borrow().iter() {
                    if let NodeData::Text { contents } = &child.data {
                        text.push_str(&contents.borrow());
                    }
                }
                let text = text.trim().to_string();
                return (!text.is_empty()).then_some(text);
            }
            _ => {}
        }
    }
    node.children.borrow().iter().find_map(find_title)
}

fn parse_html(html: &str, base: &str) -> (Vec<Piece>, Vec<CssRule>, Option<String>) {
    let t = Instant::now();
    let dom = parse_document(RcDom::default(), ParseOpts::default()).one(html);
    let mut pieces = Vec::new();
    let mut css = String::new();
    collect(&dom.document, &mut pieces, &mut css, &mut Vec::new(), base);
    let rules = parse_css(&css);
    println!(
        "[html] {} текстовых узлов, {} CSS-правил за {:?}",
        pieces.len(),
        rules.len(),
        t.elapsed()
    );
    (pieces, rules, find_title(&dom.document))
}

/// Одна часть селектора: `div.note#main`.
#[derive(Clone, Debug, Default)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
}

/// Селектор с потомками: `nav ul .item`.
#[derive(Clone, Debug)]
struct Selector {
    parts: Vec<Compound>,
    specificity: u32,
}

#[derive(Clone, Debug)]
struct CssRule {
    selector: Selector,
    props: Vec<(String, String)>,
}

fn parse_selector(text: &str) -> Option<Selector> {
    // Неподдерживаемые селекторы пропускаем целиком, чтобы не применить лишнее.
    if text.contains(|c| matches!(c, ':' | '[' | '>' | '+' | '~')) {
        return None;
    }
    let mut parts = Vec::new();
    let mut specificity = 0;
    for word in text.split_whitespace() {
        let mut part = Compound::default();
        let mut rest = word;
        while !rest.is_empty() {
            let end = rest
                .char_indices()
                .skip(1)
                .find(|(_, c)| matches!(c, '.' | '#'))
                .map_or(rest.len(), |(i, _)| i);
            let (token, tail) = rest.split_at(end);
            if let Some(class) = token.strip_prefix('.') {
                part.classes.push(class.to_string());
                specificity += 10;
            } else if let Some(id) = token.strip_prefix('#') {
                part.id = Some(id.to_string());
                specificity += 100;
            } else if token != "*" {
                part.tag = Some(token.to_lowercase());
                specificity += 1;
            }
            rest = tail;
        }
        parts.push(part);
    }
    (!parts.is_empty()).then_some(Selector { parts, specificity })
}

/// Убирает комментарии и @-блоки (@media, @keyframes), которые движок не понимает.
fn clean_css(css: &str) -> String {
    let mut no_comments = String::new();
    let mut rest = css;
    while let Some((before, after)) = rest.split_once("/*") {
        no_comments.push_str(before);
        rest = after.split_once("*/").map_or("", |(_, tail)| tail);
    }
    no_comments.push_str(rest);

    let mut out = String::new();
    let mut depth = 0;
    let mut in_at_rule = false;
    for c in no_comments.chars() {
        if depth == 0 && c == '@' {
            in_at_rule = true;
        }
        if c == '{' {
            depth += 1;
        }
        if !in_at_rule {
            out.push(c);
        }
        if c == '}' && depth > 0 {
            depth -= 1;
            if depth == 0 {
                in_at_rule = false;
            }
        }
        if c == ';' && depth == 0 {
            in_at_rule = false;
        }
    }
    out
}

fn parse_declarations(text: &str) -> Vec<(String, String)> {
    text.split(';')
        .filter_map(|d| d.split_once(':'))
        .map(|(k, v)| {
            let v = v.to_lowercase().replace("!important", "");
            (k.trim().to_lowercase(), v.trim().to_string())
        })
        .collect()
}

fn parse_css(css: &str) -> Vec<CssRule> {
    let mut rules = Vec::new();
    for block in clean_css(css).split('}') {
        let Some((sel_part, decl_part)) = block.split_once('{') else {
            continue;
        };
        let props = parse_declarations(decl_part);
        for selector in sel_part.split(',').filter_map(parse_selector) {
            rules.push(CssRule { selector, props: props.clone() });
        }
    }
    // Сортировка устойчивая: при равной специфичности побеждает более позднее правило.
    rules.sort_by_key(|r| r.selector.specificity);
    rules
}

fn parse_color(value: &str) -> Option<[u8; 3]> {
    let v = value.trim();
    if let Some(hex) = v.strip_prefix('#').filter(|h| h.chars().all(|c| c.is_ascii_hexdigit())) {
        if hex.len() == 3 {
            return Some([
                u8::from_str_radix(&hex[0..1], 16).ok()? * 17,
                u8::from_str_radix(&hex[1..2], 16).ok()? * 17,
                u8::from_str_radix(&hex[2..3], 16).ok()? * 17,
            ]);
        }
        if hex.len() == 6 {
            return Some([
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ]);
        }
    }
    if let Some(inside) = v.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let nums: Vec<u8> = inside
            .split(',')
            .filter_map(|n| n.trim().parse::<f32>().ok())
            .map(|n| n.clamp(0.0, 255.0) as u8)
            .collect();
        if nums.len() == 3 {
            return Some([nums[0], nums[1], nums[2]]);
        }
    }
    match v {
        "white" => Some([255, 255, 255]),
        "black" => Some([0, 0, 0]),
        "red" => Some([220, 40, 40]),
        "blue" => Some([40, 90, 220]),
        "gray" | "grey" => Some([120, 120, 120]),
        _ => None,
    }
}

fn compound_matches(part: &Compound, frame: &Frame) -> bool {
    let classes = frame.class.as_deref().unwrap_or("");
    part.tag.as_ref().map_or(true, |t| *t == frame.tag)
        && part.id.as_ref().map_or(true, |id| frame.id.as_ref() == Some(id))
        && part.classes.iter().all(|c| classes.split_whitespace().any(|x| x == c))
}

/// `chain` идёт от корня к элементу, для которого считается стиль.
fn selector_matches(sel: &Selector, chain: &[&Frame]) -> bool {
    let Some((last, parents)) = sel.parts.split_last() else {
        return false;
    };
    let Some((frame, mut above)) = chain.split_last() else {
        return false;
    };
    if !compound_matches(last, frame) {
        return false;
    }
    for part in parents.iter().rev() {
        let Some(i) = above.iter().rposition(|f| compound_matches(part, f)) else {
            return false;
        };
        above = &above[..i];
    }
    true
}

#[derive(Clone, Debug)]
struct Style {
    font_size: f32,
    color: [u8; 3],
    bg: Option<[u8; 3]>,
    margin_bottom: f32,
    bold: bool,
    block: bool,
    hidden: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            font_size: 16.0,
            color: [32, 33, 36],
            bg: None,
            margin_bottom: 10.0,
            bold: false,
            block: false,
            hidden: false,
        }
    }
}

fn apply_declarations(style: &mut Style, props: &[(String, String)]) {
    for (k, v) in props {
        match k.as_str() {
            "color" => {
                if let Some(c) = parse_color(v) {
                    style.color = c;
                }
            }
            "background" | "background-color" => {
                if let Some(c) = parse_color(v) {
                    style.bg = Some(c);
                }
            }
            "font-size" => {
                if let Some(num) = v.trim_end_matches("px").parse::<f32>().ok() {
                    style.font_size = num.clamp(8.0, 96.0);
                }
            }
            "display" => {
                style.hidden |= v.starts_with("none");
            }
            "font-weight" => {
                if matches!(v.as_str(), "bold" | "700" | "800" | "900") {
                    style.bold = true;
                }
            }
            "margin-bottom" => {
                if let Some(num) = v.trim_end_matches("px").parse::<f32>().ok() {
                    style.margin_bottom = num.clamp(0.0, 200.0);
                }
            }
            _ => {}
        }
    }
}

fn compute_style(piece: &Piece, rules: &[CssRule]) -> Style {
    let own = Frame {
        tag: piece.tag.clone(),
        class: piece.class.clone(),
        id: piece.id.clone(),
        inline_style: piece.inline_style.clone(),
        href: None,
    };
    let mut chain: Vec<&Frame> = piece.ancestors.iter().collect();
    // Для текста последний предок уже равен самому элементу, для br/hr — нет.
    chain.push(&own);

    let mut s = Style::default();
    for i in 0..chain.len() {
        let frame = chain[i];
        // Фон и отступ не наследуются; цвет, шрифт и скрытость — переходят потомкам.
        s.bg = None;
        s.margin_bottom = 10.0;
        match frame.tag.as_str() {
            "h1" => { s.font_size = 32.0; s.bold = true; s.margin_bottom = 18.0; }
            "h2" => { s.font_size = 26.0; s.bold = true; s.margin_bottom = 14.0; }
            "h3" => { s.font_size = 21.0; s.bold = true; s.margin_bottom = 12.0; }
            "hr" => s.margin_bottom = 4.0,
            _ => {}
        }
        for rule in rules {
            if selector_matches(&rule.selector, &chain[..=i]) {
                apply_declarations(&mut s, &rule.props);
            }
        }
        apply_declarations(&mut s, &parse_declarations(&frame.inline_style));
    }
    s.block = is_block_tag(&piece.tag);
    s
}

// ---------------------------------------------------------------------------
// Раскладка: потоки inline-элементов, перенос по словам, hit-боксы ссылок
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Span {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    text: String,
    size: f32,
    color: [u8; 3],
    underline: bool,
    href: Option<String>,
}

#[derive(Clone, Debug)]
struct LineBox {
    y: i32,
    height: i32,
    bg: Option<[u8; 3]>,
    spans: Vec<Span>,
}

#[derive(Default)]
struct Document {
    pieces: Vec<Piece>,
    rules: Vec<CssRule>,
    title: Option<String>,
    lines: Vec<LineBox>,
    page_height: i32,
}

fn layout_flow(
    pieces: &[Piece],
    rules: &[CssRule],
    font: &Font,
    max_w: f32,
    start_y: i32,
    bg: Option<[u8; 3]>,
    margin_bottom: i32,
    out: &mut Vec<LineBox>,
) -> i32 {
    let max_size = pieces
        .iter()
        .map(|p| compute_style(p, rules).font_size)
        .fold(16.0_f32, f32::max);
    let line_h = (max_size * 1.4) as i32;

    let mut rows: Vec<Vec<Span>> = vec![Vec::new()];
    let mut cursor_x: f32 = 0.0;

    for piece in pieces {
        let style = compute_style(piece, rules);
        let color = if piece.href.is_some() {
            [32, 96, 210]
        } else {
            style.color
        };
        let underline = piece.href.is_some();
        let space_w = font.metrics(' ', style.font_size).advance_width;

        for word in piece.text.split_whitespace() {
            let word_w: f32 = word
                .chars()
                .map(|c| font.metrics(c, style.font_size).advance_width)
                .sum();
            let need_space = !rows.last().unwrap().is_empty() && cursor_x > 0.0;
            let prefix_w = if need_space { space_w } else { 0.0 };

            if cursor_x + prefix_w + word_w > max_w && !rows.last().unwrap().is_empty() {
                rows.push(Vec::new());
                cursor_x = 0.0;
            }
            let leading = if cursor_x > 0.0 && !rows.last().unwrap().is_empty() {
                cursor_x += space_w;
                " ".to_string()
            } else {
                String::new()
            };

            if word_w > max_w {
                for c in word.chars() {
                    let cw = font.metrics(c, style.font_size).advance_width;
                    if cursor_x + cw > max_w && !rows.last().unwrap().is_empty() {
                        rows.push(Vec::new());
                        cursor_x = 0.0;
                    }
                    rows.last_mut().unwrap().push(Span {
                        x: cursor_x as i32,
                        y: 0,
                        width: cw as i32,
                        height: line_h,
                        text: c.to_string(),
                        size: style.font_size,
                        color,
                        underline,
                        href: piece.href.clone(),
                    });
                    cursor_x += cw;
                }
            } else {
                let text = format!("{leading}{word}");
                let width = prefix_w + word_w;
                rows.last_mut().unwrap().push(Span {
                    x: cursor_x as i32,
                    y: 0,
                    width: width as i32,
                    height: line_h,
                    text,
                    size: style.font_size,
                    color,
                    underline,
                    href: piece.href.clone(),
                });
                cursor_x += width;
            }
        }
    }

    let n = rows.len().max(1);
    let flow_h = n as i32 * line_h;
    for (i, mut spans) in rows.into_iter().enumerate() {
        let y = start_y + i as i32 * line_h;
        for s in &mut spans {
            s.y = y;
        }
        out.push(LineBox { y, height: line_h, bg, spans });
    }
    start_y + flow_h + margin_bottom
}

impl Document {
    fn layout(&mut self, width: u32, font: &Font) {
        let t = Instant::now();
        let max_w = (width as i32 - 2 * PAD).max(100) as f32;
        self.lines.clear();
        let mut y = HEADER + 20;
        let mut flow: Vec<Piece> = Vec::new();
        let mut flow_style: Option<Style> = None;

        for piece in &self.pieces {
            let style = compute_style(piece, &self.rules);
            if style.hidden {
                continue;
            }
            if piece.tag == "br" || piece.tag == "hr" {
                if !flow.is_empty() {
                    let fs = flow_style.take().unwrap();
                    y = layout_flow(
                        &flow, &self.rules, font, max_w, y, fs.bg, fs.margin_bottom as i32,
                        &mut self.lines,
                    );
                    flow.clear();
                }
                let blank_h = if piece.tag == "hr" { 12 } else { (style.font_size * 1.4) as i32 };
                self.lines.push(LineBox { y, height: blank_h, bg: None, spans: Vec::new() });
                y += blank_h + style.margin_bottom as i32;
                continue;
            }
            if style.block {
                if !flow.is_empty() {
                    let fs = flow_style.take().unwrap();
                    y = layout_flow(
                        &flow, &self.rules, font, max_w, y, fs.bg, fs.margin_bottom as i32,
                        &mut self.lines,
                    );
                    flow.clear();
                }
                y = layout_flow(
                    std::slice::from_ref(piece), &self.rules, font, max_w, y,
                    style.bg, style.margin_bottom as i32, &mut self.lines,
                );
            } else {
                if flow_style.is_none() {
                    flow_style = Some(style);
                }
                flow.push(piece.clone());
            }
        }
        if !flow.is_empty() {
            let fs = flow_style.take().unwrap();
            y = layout_flow(
                &flow, &self.rules, font, max_w, y, fs.bg, fs.margin_bottom as i32,
                &mut self.lines,
            );
        }
        self.page_height = (y + 40).max(HEADER + 100);
        println!("[layout] {} строк за {:?}", self.lines.len(), t.elapsed());
    }

    fn hit_link(&self, x: f32, y: f32) -> Option<String> {
        for line in &self.lines {
            if y < line.y as f32 || y > (line.y + line.height) as f32 {
                continue;
            }
            for span in &line.spans {
                if span.href.is_some()
                    && x >= span.x as f32
                    && x <= (span.x + span.width) as f32
                {
                    return span.href.clone();
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Отрисовка
// ---------------------------------------------------------------------------

/// Готовые картинки букв: (символ, размер, цвет) -> растр.
type GlyphCache = HashMap<(char, u32, [u8; 3]), (fontdue::Metrics, Option<Pixmap>)>;

fn rasterize_glyph(font: &Font, c: char, size: f32, color: [u8; 3]) -> (fontdue::Metrics, Option<Pixmap>) {
    let (m, bitmap) = font.rasterize(c, size);
    let glyph = Pixmap::new(m.width as u32, m.height as u32).map(|mut g| {
        for (dst, &a) in g.data_mut().chunks_exact_mut(4).zip(&bitmap) {
            let mul = |v: u8| (v as u32 * a as u32 / 255) as u8;
            dst.copy_from_slice(&[mul(color[0]), mul(color[1]), mul(color[2]), a]);
        }
        g
    });
    (m, glyph)
}

fn draw_text(
    cache: &mut GlyphCache,
    canvas: &mut Pixmap,
    font: &Font,
    text: &str,
    x: i32,
    baseline: i32,
    size: f32,
    color: [u8; 3],
) {
    let mut cursor = x as f32;
    for c in text.chars() {
        let (m, glyph) = cache
            .entry((c, size.to_bits(), color))
            .or_insert_with(|| rasterize_glyph(font, c, size, color));
        if let Some(g) = glyph {
            canvas.draw_pixmap(
                cursor as i32 + m.xmin,
                baseline - m.height as i32 - m.ymin,
                g.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
        cursor += m.advance_width;
    }
}

fn fill_rect(pix: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: [u8; 3]) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    if let Some(r) = Rect::from_xywh(x, y, w, h) {
        let mut p = Paint::default();
        p.set_color_rgba8(color[0], color[1], color[2], 255);
        pix.fill_rect(r, &p, Transform::identity(), None);
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Back,
    Forward,
    Reload,
}

fn fill_round(pix: &mut Pixmap, (x, y, w, h): (f32, f32, f32, f32), radius: f32, color: [u8; 3]) {
    let r = radius.min(w / 2.0).min(h / 2.0);
    let mut path = PathBuilder::new();
    path.move_to(x + r, y);
    path.line_to(x + w - r, y);
    path.quad_to(x + w, y, x + w, y + r);
    path.line_to(x + w, y + h - r);
    path.quad_to(x + w, y + h, x + w - r, y + h);
    path.line_to(x + r, y + h);
    path.quad_to(x, y + h, x, y + h - r);
    path.line_to(x, y + r);
    path.quad_to(x, y, x + r, y);
    path.close();
    if let Some(path) = path.finish() {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color[0], color[1], color[2], 255);
        pix.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn draw_icon(pix: &mut Pixmap, (x, y, w, h): (f32, f32, f32, f32), icon: Icon, color: [u8; 3]) {
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let mut path = PathBuilder::new();
    match icon {
        Icon::Back => {
            path.move_to(cx + 3.0, cy - 7.0);
            path.line_to(cx - 4.0, cy);
            path.line_to(cx + 3.0, cy + 7.0);
        }
        Icon::Forward => {
            path.move_to(cx - 3.0, cy - 7.0);
            path.line_to(cx + 4.0, cy);
            path.line_to(cx - 3.0, cy + 7.0);
        }
        Icon::Reload => {
            // Дуга в 300 градусов и наконечник стрелки.
            for i in 0..=30 {
                let a = (i as f32 * 10.0 - 30.0).to_radians();
                let (px, py) = (cx + 7.5 * a.cos(), cy + 7.5 * a.sin());
                if i == 0 { path.move_to(px, py) } else { path.line_to(px, py) }
            }
            path.move_to(cx + 7.5, cy - 8.0);
            path.line_to(cx + 6.5, cy - 3.75);
            path.line_to(cx + 2.0, cy - 4.5);
        }
    }
    if let Some(path) = path.finish() {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color[0], color[1], color[2], 255);
        let stroke = Stroke { width: 2.0, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Stroke::default() };
        pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn render(
    width: u32,
    height: u32,
    font: &Font,
    doc: &Document,
    url: &str,
    input: &str,
    editing: bool,
    status: &str,
    hover_link: &Option<String>,
    scroll: i32,
    cache: &mut GlyphCache,
    mouse: (f32, f32),
    can_back: bool,
    can_forward: bool,
    loading: bool,
) -> Pixmap {
    let t = Instant::now();
    let mut pix = Pixmap::new(width, height).unwrap();
    pix.fill(Color::from_rgba8(255, 255, 255, 255));

    // Панель навигации: мягкий градиент, круглые кнопки, строка-«таблетка».
    for y in 0..HEADER {
        let t = y as f32 / HEADER as f32;
        let mix = |a: f32, b: f32| (a + (b - a) * t) as u8;
        fill_rect(&mut pix, 0.0, y as f32, width as f32, 1.0, [mix(34.0, 22.0), mix(30.0, 24.0), mix(48.0, 34.0)]);
    }
    for (rect, icon, enabled) in [
        (BTN_BACK, Icon::Back, can_back),
        (BTN_FWD, Icon::Forward, can_forward),
        (BTN_RELOAD, Icon::Reload, true),
    ] {
        if enabled && in_rect(mouse.0, mouse.1, rect) {
            fill_round(&mut pix, rect, 20.0, [62, 56, 84]);
        }
        let color = if enabled { [232, 230, 242] } else { [98, 96, 112] };
        draw_icon(&mut pix, rect, icon, color);
    }

    let ar = addr_rect(width);
    let border = if editing {
        ACCENT
    } else if in_rect(mouse.0, mouse.1, ar) {
        [92, 86, 118]
    } else {
        [62, 58, 80]
    };
    fill_round(&mut pix, ar, 20.0, border);
    fill_round(&mut pix, (ar.0 + 1.0, ar.1 + 1.0, ar.2 - 2.0, ar.3 - 2.0), 19.0, [40, 37, 56]);
    let mut shown = if editing { format!("{input}|") } else { url.to_string() };
    // Длинный адрес не должен вылезать за строку: при вводе видим конец, иначе начало.
    let text_w = |t: &str| t.chars().map(|c| font.metrics(c, 14.0).advance_width).sum::<f32>();
    while !shown.is_empty() && text_w(&shown) > ar.2 - 36.0 {
        if editing { shown.remove(0); } else { shown.pop(); }
    }
    draw_text(cache, &mut pix, font, &shown, (ar.0 + 18.0) as i32, 37, 14.0, [236, 234, 246]);

    // Полоска загрузки под панелью.
    if loading {
        fill_rect(&mut pix, 0.0, (HEADER - 3) as f32, width as f32, 3.0, ACCENT);
    }

    let mut content_top = HEADER;
    if !status.is_empty() {
        fill_rect(&mut pix, 0.0, HEADER as f32, width as f32, STATUS_H as f32, [120, 36, 40]);
        draw_text(cache, &mut pix, font, status, PAD, HEADER + 18, 13.0, [255, 240, 240]);
        content_top += STATUS_H;
    }

    for line in &doc.lines {
        let bottom = line.y + line.height;
        if bottom < content_top - scroll || line.y - scroll >= height as i32 {
            continue;
        }
        let sy = line.y - scroll;
        if let Some(bg) = line.bg {
            fill_rect(&mut pix, 0.0, (sy + 2).max(content_top) as f32, width as f32, (line.height - 4).max(0) as f32, bg);
        }
        for span in &line.spans {
            let hovered = hover_link.as_ref() == span.href.as_ref() && span.href.is_some();
            let color = if hovered { [200, 65, 45] } else { span.color };
            let sy_span = span.y - scroll;
            let baseline = sy_span + span.height * 3 / 4;
            draw_text(cache, &mut pix, font, &span.text, PAD + span.x, baseline, span.size, color);
            if span.underline {
                let u_color = if hovered { [200, 65, 45] } else { [32, 96, 210] };
                fill_rect(
                    &mut pix,
                    (PAD + span.x) as f32,
                    (sy_span + span.height - 3) as f32,
                    span.width as f32,
                    if hovered { 2.0 } else { 1.0 },
                    u_color,
                );
            }
        }
    }
    println!("[paint] {:?}", t.elapsed());
    pix
}

// ---------------------------------------------------------------------------
// Приложение
// ---------------------------------------------------------------------------

type Parsed = Result<(Vec<Piece>, Vec<CssRule>, Option<String>), String>;

struct Loaded {
    id: u64,
    url: String,
    push_history: bool,
    result: Parsed,
}

/// Состояние неактивной вкладки. Активная живёт прямо в полях `App`.
#[derive(Default)]
struct Tab {
    doc: Document,
    url: String,
    history: Vec<String>,
    history_pos: usize,
    scroll: i32,
    status: String,
    load_id: u64,
    loading: bool,
}

fn tab_title(doc: &Document, url: &str) -> String {
    let name = doc.title.as_deref().unwrap_or(url);
    if name.is_empty() { "Новая вкладка".into() } else { name.to_string() }
}

fn render_sidebar(
    pix: &mut Pixmap,
    cache: &mut GlyphCache,
    font: &Font,
    titles: &[String],
    active: usize,
    mouse: (f32, f32),
) {
    let height = pix.height() as f32;
    fill_rect(pix, 0.0, 0.0, SIDEBAR as f32, height, [24, 22, 34]);
    let hover = if in_rect(mouse.0, mouse.1, NEW_TAB) { [62, 56, 84] } else { [40, 37, 56] };
    fill_round(pix, NEW_TAB, 20.0, hover);
    draw_text(cache, pix, font, "+  Новая вкладка", 30, 37, 14.0, [232, 230, 242]);

    for (i, title) in titles.iter().enumerate() {
        let rect = tab_rect(i);
        let hovered = in_rect(mouse.0, mouse.1, rect);
        if i == active || hovered {
            fill_round(pix, rect, 12.0, if i == active { [62, 56, 84] } else { [40, 37, 56] });
        }
        let mut short = String::new();
        let mut w = 0.0;
        for c in title.chars() {
            w += font.metrics(c, 13.0).advance_width;
            if w > rect.2 - 46.0 {
                break;
            }
            short.push(c);
        }
        let color = if i == active { ACCENT } else { [190, 187, 204] };
        draw_text(cache, pix, font, &short, 22, rect.1 as i32 + 23, 13.0, color);
        if i == active || hovered {
            draw_text(cache, pix, font, "×", close_rect(i).0 as i32 + 8, rect.1 as i32 + 23, 15.0, [190, 187, 204]);
        }
    }
}

struct App {
    tabs: Vec<Tab>,
    active: usize,
    next_load_id: u64,
    proxy: EventLoopProxy<Loaded>,
    load_id: u64,
    loading: bool,
    glyphs: GlyphCache,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    font: Font,
    doc: Document,
    url: String,
    history: Vec<String>,
    history_pos: usize,
    pending_url: Option<String>,
    scroll: i32,
    width: u32,
    height: u32,
    input: String,
    editing: bool,
    modifiers: ModifiersState,
    hover_link: Option<String>,
    status: String,
    mouse_x: f32,
    mouse_y: f32,
}

impl App {
    fn new(font: Font, start_url: String, proxy: EventLoopProxy<Loaded>) -> Self {
        Self {
            proxy,
            load_id: 0,
            tabs: vec![Tab::default()],
            active: 0,
            next_load_id: 0,
            loading: false,
            glyphs: HashMap::new(),
            window: None,
            surface: None,
            font,
            doc: Document::default(),
            url: start_url.clone(),
            history: Vec::new(),
            history_pos: 0,
            pending_url: Some(start_url),
            scroll: 0,
            width: 900,
            height: 700,
            input: String::new(),
            editing: false,
            modifiers: ModifiersState::empty(),
            hover_link: None,
            status: String::new(),
            mouse_x: 0.0,
            mouse_y: 0.0,
        }
    }

    fn clamp_scroll(&mut self) {
        let visible = (self.height as i32 - HEADER - STATUS_H).max(100);
        self.scroll = self.scroll.clamp(0, (self.doc.page_height - visible).max(0));
    }

    fn redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Запускает загрузку в фоне: окно не зависает.
    fn load(&mut self, url: String, push_history: bool) {
        if url.is_empty() {
            return;
        }
        self.next_load_id += 1;
        self.load_id = self.next_load_id;
        self.loading = true;
        let id = self.load_id;
        let proxy = self.proxy.clone();
        self.editing = false;
        if let Some(w) = &self.window {
            w.set_title("MICA — загрузка…");
        }
        self.redraw();
        std::thread::spawn(move || {
            let result = fetch(&url).map(|html| parse_html(&html, &url));
            // Ошибка отправки значит, что окно уже закрыто.
            let _ = proxy.send_event(Loaded { id, url, push_history, result });
        });
    }

    fn finish_load(&mut self, msg: Loaded) {
        // Пока грузилось, пользователь мог открыть другую страницу.
        if msg.id == self.load_id {
            self.apply_load(msg);
            return;
        }
        // Ответ для фоновой вкладки: временно делаем её текущей.
        let found = (0..self.tabs.len()).find(|&i| i != self.active && self.tabs[i].load_id == msg.id);
        if let Some(i) = found {
            let mut tab = std::mem::take(&mut self.tabs[i]);
            self.swap_tab(&mut tab);
            let editing = self.editing;
            self.apply_load(msg);
            self.editing = editing;
            self.swap_tab(&mut tab);
            self.tabs[i] = tab;
            self.update_title();
            self.redraw();
        }
    }

    fn swap_tab(&mut self, tab: &mut Tab) {
        use std::mem::swap;
        swap(&mut self.doc, &mut tab.doc);
        swap(&mut self.url, &mut tab.url);
        swap(&mut self.history, &mut tab.history);
        swap(&mut self.history_pos, &mut tab.history_pos);
        swap(&mut self.scroll, &mut tab.scroll);
        swap(&mut self.status, &mut tab.status);
        swap(&mut self.load_id, &mut tab.load_id);
        swap(&mut self.loading, &mut tab.loading);
    }

    fn update_title(&self) {
        if let Some(w) = &self.window {
            w.set_title(&format!("MICA — {}", tab_title(&self.doc, &self.url)));
        }
    }

    /// Убирает текущую вкладку в список и достаёт вкладку `i`.
    fn switch_tab(&mut self, i: usize) {
        if i == self.active || i >= self.tabs.len() {
            return;
        }
        let mut current = Tab::default();
        self.swap_tab(&mut current);
        self.tabs[self.active] = current;
        self.active = i;
        let mut next = std::mem::take(&mut self.tabs[i]);
        self.swap_tab(&mut next);
        self.show_tab();
    }

    fn show_tab(&mut self) {
        self.editing = false;
        self.hover_link = None;
        self.doc.layout(self.width, &self.font);
        self.clamp_scroll();
        self.update_title();
        self.redraw();
    }

    fn new_tab(&mut self) {
        // Больше вкладок в панель пока не помещается: прокрутки списка нет.
        if tab_rect(self.tabs.len()).1 + TAB_H > self.height as f32 {
            return;
        }
        self.tabs.push(Tab::default());
        self.switch_tab(self.tabs.len() - 1);
        self.focus_address();
    }

    fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            self.swap_tab(&mut Tab::default());
            self.show_tab();
            self.focus_address();
        } else if i == self.active {
            self.tabs.remove(i);
            self.active = i.min(self.tabs.len() - 1);
            let mut next = std::mem::take(&mut self.tabs[self.active]);
            self.swap_tab(&mut next);
            self.show_tab();
        } else {
            self.tabs.remove(i);
            if i < self.active {
                self.active -= 1;
            }
            self.redraw();
        }
    }

    fn apply_load(&mut self, msg: Loaded) {
        self.loading = false;
        let Loaded { url, push_history, result, .. } = msg;
        match result {
            Ok((pieces, rules, title)) => {
                self.doc = Document { pieces, rules, title, lines: Vec::new(), page_height: 0 };
                self.url = url.clone();
                if push_history {
                    self.history.truncate(self.history_pos + 1);
                    self.history.push(url);
                    self.history_pos = self.history.len() - 1;
                }
                self.doc.layout(self.width, &self.font);
                self.scroll = 0;
                self.status.clear();
                self.editing = false;
                self.hover_link = None;
            }
            Err(e) => {
                self.status = e;
                self.editing = false;
            }
        }
        self.clamp_scroll();
        if let Some(w) = &self.window {
            w.set_title(&format!("MICA — {}", self.doc.title.as_ref().unwrap_or(&self.url)));
        }
        self.redraw();
    }

    fn navigate(&mut self, raw: &str) {
        match normalize_url(raw) {
            Ok(u) => self.load(u, true),
            Err(e) => {
                self.status = e;
                self.editing = false;
                self.redraw();
            }
        }
    }

    fn go_back(&mut self) {
        if self.history_pos > 0 {
            self.history_pos -= 1;
            let u = self.history[self.history_pos].clone();
            self.load(u, false);
        }
    }

    fn go_forward(&mut self) {
        if self.history_pos + 1 < self.history.len() {
            self.history_pos += 1;
            let u = self.history[self.history_pos].clone();
            self.load(u, false);
        }
    }

    fn focus_address(&mut self) {
        self.editing = true;
        self.input.clear();
        self.redraw();
    }

    fn on_key(&mut self, key: Key, physical: PhysicalKey, text: Option<&str>) {
        let ctrl = self.modifiers.control_key();
        let alt = self.modifiers.alt_key();

        if ctrl {
            match physical {
                PhysicalKey::Code(KeyCode::KeyL) => return self.focus_address(),
                PhysicalKey::Code(KeyCode::KeyT) => return self.new_tab(),
                PhysicalKey::Code(KeyCode::KeyW) => return self.close_tab(self.active),
                PhysicalKey::Code(KeyCode::Tab) => {
                    return self.switch_tab((self.active + 1) % self.tabs.len());
                }
                _ => {}
            }
        }
        if alt && key == Key::Named(NamedKey::ArrowLeft) {
            self.go_back();
            return;
        }
        if alt && key == Key::Named(NamedKey::ArrowRight) {
            self.go_forward();
            return;
        }
        if key == Key::Named(NamedKey::F5) {
            let u = self.url.clone();
            self.load(u, false);
            return;
        }

        if self.editing {
            match key {
                Key::Named(NamedKey::Enter) => {
                    let s = self.input.clone();
                    self.navigate(&s);
                }
                Key::Named(NamedKey::Escape) => {
                    self.editing = false;
                    self.redraw();
                }
                Key::Named(NamedKey::Backspace) => {
                    self.input.pop();
                    self.redraw();
                }
                _ => {
                    if !ctrl && !alt {
                        if let Some(t) = text {
                            self.input.push_str(t);
                            self.redraw();
                        }
                    }
                }
            }
            return;
        }

        match key {
            Key::Named(NamedKey::ArrowDown) => self.scroll += 60,
            Key::Named(NamedKey::ArrowUp) => self.scroll -= 60,
            Key::Named(NamedKey::PageDown) => self.scroll += 500,
            Key::Named(NamedKey::PageUp) => self.scroll -= 500,
            Key::Named(NamedKey::Home) => self.scroll = 0,
            Key::Named(NamedKey::End) => self.scroll = self.doc.page_height,
            _ => {}
        }
        self.clamp_scroll();
        self.redraw();
    }

    fn on_mouse_down(&mut self, x: f32, y: f32) {
        if x < SIDEBAR as f32 {
            if in_rect(x, y, NEW_TAB) {
                self.new_tab();
                return;
            }
            for i in 0..self.tabs.len() {
                if in_rect(x, y, close_rect(i)) {
                    self.close_tab(i);
                    return;
                }
                if in_rect(x, y, tab_rect(i)) {
                    self.switch_tab(i);
                    return;
                }
            }
            return;
        }
        let x = x - SIDEBAR as f32;
        if in_rect(x, y, BTN_BACK) {
            self.go_back();
            return;
        }
        if in_rect(x, y, BTN_FWD) {
            self.go_forward();
            return;
        }
        if in_rect(x, y, BTN_RELOAD) {
            let u = self.url.clone();
            self.load(u, false);
            return;
        }
        if in_rect(x, y, addr_rect(self.width)) {
            self.focus_address();
            return;
        }
        if let Some(href) = self.doc.hit_link(x, y + self.scroll as f32) {
            self.navigate(&href);
        }
    }

    fn on_cursor_moved(&mut self, x: f32, y: f32) {
        // Подсветка панелей следует за мышью.
        if x < (SIDEBAR + 8) as f32 || y <= (HEADER + 8) as f32 {
            self.redraw();
        }
        let x = x - SIDEBAR as f32;
        let link = if y > HEADER as f32 && x >= 0.0 {
            self.doc.hit_link(x, y + self.scroll as f32)
        } else {
            None
        };
        if link != self.hover_link {
            self.hover_link = link;
            if let Some(w) = &self.window {
                w.set_cursor(if self.hover_link.is_some() {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Default
                });
            }
            self.redraw();
        }
    }
}

impl ApplicationHandler<Loaded> for App {
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, msg: Loaded) {
        self.finish_load(msg);
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window = Arc::new(
            event_loop
                .create_window(
                    WindowAttributes::default()
                        .with_title("MICA — мини-движок")
                        .with_inner_size(LogicalSize::new(1100.0, 700.0)),
                )
                .unwrap(),
        );
        let context = softbuffer::Context::new(window.clone()).unwrap();
        let surface = softbuffer::Surface::new(&context, window.clone()).unwrap();
        self.window = Some(window);
        self.surface = Some(surface);
        if let Some(u) = self.pending_url.take() {
            self.navigate(&u);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => (y * 40.0) as i32,
                    MouseScrollDelta::PixelDelta(p) => p.y as i32,
                };
                self.scroll -= dy;
                self.clamp_scroll();
                self.redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                self.mouse_x = -1.0;
                self.mouse_y = -1.0;
                self.redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_x = position.x as f32;
                self.mouse_y = position.y as f32;
                self.on_cursor_moved(self.mouse_x, self.mouse_y);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.on_mouse_down(self.mouse_x, self.mouse_y);
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Back, .. } => {
                self.go_back();
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Forward, .. } => {
                self.go_forward();
            }
            WindowEvent::KeyboardInput {
                event: winit::event::KeyEvent { state: ElementState::Pressed, logical_key, physical_key, text, .. },
                ..
            } => {
                self.on_key(logical_key, physical_key, text.as_deref());
            }
            WindowEvent::RedrawRequested => {
                let Some(window) = &self.window else { return };
                let Some(surface) = &mut self.surface else { return };
                let size = window.inner_size();
                let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
                let page_w = w.get().saturating_sub(SIDEBAR).max(200);
                if page_w != self.width || h.get() != self.height {
                    self.width = page_w;
                    self.height = h.get();
                    self.doc.layout(self.width, &self.font);
                    let visible = (self.height as i32 - HEADER - STATUS_H).max(100);
                    self.scroll = self.scroll.clamp(0, (self.doc.page_height - visible).max(0));
                }
                surface.resize(w, h).unwrap();
                let pix = render(
                    page_w, h.get(), &self.font, &self.doc, &self.url, &self.input,
                    self.editing, &self.status, &self.hover_link, self.scroll,
                    &mut self.glyphs,
                    (self.mouse_x - SIDEBAR as f32, self.mouse_y),
                    self.history_pos > 0,
                    self.history_pos + 1 < self.history.len(),
                    self.loading,
                );
                let mut full = Pixmap::new(w.get(), h.get()).unwrap();
                full.draw_pixmap(SIDEBAR as i32, 0, pix.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
                let titles: Vec<String> = (0..self.tabs.len())
                    .map(|i| {
                        if i == self.active {
                            tab_title(&self.doc, &self.url)
                        } else {
                            tab_title(&self.tabs[i].doc, &self.tabs[i].url)
                        }
                    })
                    .collect();
                render_sidebar(&mut full, &mut self.glyphs, &self.font, &titles, self.active, (self.mouse_x, self.mouse_y));
                let mut buffer = surface.buffer_mut().unwrap();
                for (dst, px) in buffer.iter_mut().zip(full.data().chunks_exact(4)) {
                    *dst = ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32);
                }
                buffer.present().unwrap();
            }
            _ => {}
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let start = std::env::args().nth(1).unwrap_or_else(|| "https://ya.ru".into());
    let font_data = std::fs::read("C:\\Windows\\Fonts\\segoeui.ttf")
        .or_else(|_| std::fs::read("C:\\Windows\\Fonts\\arial.ttf"))?;
    let font = Font::from_bytes(font_data, FontSettings::default())?;

    let event_loop = winit::event_loop::EventLoop::<Loaded>::with_user_event().build()?;
    let mut app = App::new(font, start, event_loop.create_proxy());
    event_loop.run_app(&mut app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color_of(html: &str, word: &str) -> [u8; 3] {
        let (pieces, rules, _) = parse_html(html, "https://example.com/");
        let piece = pieces.iter().find(|p| p.text.trim() == word).unwrap();
        compute_style(piece, &rules).color
    }

    #[test]
    fn inheritance_and_selectors() {
        let html = "<style>/* c */ @media print { p { color: black } } \
            body { color: red } div .a.b { color: blue }</style>\
            <body><p>one</p><div><p class='b a'>two</p></div></body>";
        assert_eq!(color_of(html, "one"), [220, 40, 40]);
        assert_eq!(color_of(html, "two"), [40, 90, 220]);
    }

    #[test]
    fn broken_color_does_not_panic() {
        assert_eq!(parse_color("#a\u{44f}"), None);
        assert!(parse_selector("\u{44f}.x").is_some());
    }
}
