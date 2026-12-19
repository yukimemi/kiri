use anyhow::{Context as _, Result, bail, ensure};
use kiri_core::{LabelSpan, LabelStyle, StyledLabel};
use serde::Deserialize;
use std::{borrow::Cow, cell::RefCell, collections::HashMap, fmt::Write as _, io, sync::Arc};
use teravars::{Context, Engine, Kwargs, State, TeraResult};

pub(super) type DisplayFormat = Arc<dyn Fn(&Context) -> Result<StyledLabel, String> + Send + Sync>;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DisplayPart {
    text: String,
    style: LabelStyle,
}

const EMIT_PART: &str = "__kiri_display_part";

pub(super) fn default_files() -> Result<DisplayFormat> {
    compile(
        "files",
        "{{ parts.name }}{{ parts.dir }}",
        Some(HashMap::from([
            (
                "name".into(),
                DisplayPart {
                    text: "{{ path | path_file_name }}".into(),
                    style: LabelStyle::Accent,
                },
            ),
            (
                "dir".into(),
                DisplayPart {
                    text: "{% set parent = path | path_parent %}{% if parent %}  {{ parent }}{% endif %}"
                        .into(),
                    style: LabelStyle::Muted,
                },
            ),
        ])),
    )
}

pub(super) fn compile(
    picker: &str,
    source: &str,
    parts: Option<HashMap<String, DisplayPart>>,
) -> Result<DisplayFormat> {
    let name = format!("pickers.{picker}.display_format");
    let mut engine = Engine::new();
    let configured = parts.is_some();
    let mut part_templates = Vec::new();
    let mut ids = HashMap::new();
    for (part_name, part) in parts.into_iter().flatten() {
        let template_name = format!("pickers.{picker}.display_parts.{part_name}.text");
        ensure!(
            is_part_name(&part_name),
            "invalid display part name {part_name:?} in pickers.{picker}.display_parts"
        );
        engine
            .tera_mut()
            .add_raw_template(&template_name, &part.text)
            .with_context(|| format!("compiling {template_name}"))?;
        ids.insert(part_name, part_templates.len());
        part_templates.push((template_name, part.style));
    }

    let layout = if configured {
        rewrite_layout(source, &ids).with_context(|| format!("compiling {name}"))?
    } else {
        Cow::Borrowed(source)
    };
    let styled = matches!(&layout, Cow::Owned(_));
    if styled {
        engine.register_function(EMIT_PART, record_part);
    }
    engine
        .tera_mut()
        .add_raw_template(&name, &layout)
        .with_context(|| format!("compiling {name}"))?;
    let templates = std::mem::take(engine.tera_mut());
    if !styled {
        return Ok(Arc::new(move |context| {
            templates
                .render(&name, context)
                .map(|text| StyledLabel {
                    text,
                    styles: Vec::new(),
                })
                .map_err(|error| format!("rendering {name}: {error:#}"))
        }));
    }

    Ok(Arc::new(move |context| {
        let result = templates.render_to(&name, context, LayoutWriter);
        let rendered = LAYOUT.with_borrow_mut(std::mem::take);
        result.map_err(|error| format!("rendering {name}: {error:#}"))?;
        let plain = String::from_utf8(rendered.plain).expect("Tera renders UTF-8");
        if rendered.parts.is_empty() {
            return Ok(StyledLabel {
                text: plain,
                styles: Vec::new(),
            });
        }

        let mut text = String::with_capacity(plain.len());
        let mut styles = Vec::with_capacity(rendered.parts.len());
        let mut part_text = vec![None; part_templates.len()];
        let mut previous = 0;
        for (offset, id) in rendered.parts {
            text.push_str(&plain[previous..offset]);
            previous = offset;
            let (template, style) = &part_templates[id];
            let value = &mut part_text[id];
            if value.is_none() {
                *value = Some(
                    templates
                        .render(template, context)
                        .map_err(|error| format!("rendering {template}: {error:#}"))?,
                );
            }
            let start = text.len();
            text.push_str(value.as_deref().unwrap());
            if start != text.len() {
                styles.push(LabelSpan {
                    start,
                    end: text.len(),
                    style: *style,
                });
            }
        }
        text.push_str(&plain[previous..]);
        Ok(StyledLabel { text, styles })
    }))
}

#[derive(Default)]
struct RenderedLayout {
    plain: Vec<u8>,
    parts: Vec<(usize, usize)>,
}

// `render_to` is synchronous. Plain byte writes and direct part emissions use
// the same per-thread stream, so candidate data cannot impersonate an emission.
thread_local! {
    static LAYOUT: RefCell<RenderedLayout> = const { RefCell::new(RenderedLayout {
        plain: Vec::new(),
        parts: Vec::new(),
    }) };
}

struct LayoutWriter;

impl io::Write for LayoutWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LAYOUT.with_borrow_mut(|layout| layout.plain.extend_from_slice(bytes));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn record_part(kwargs: Kwargs, _: &State<'_>) -> TeraResult<&'static str> {
    let id = kwargs.must_get::<usize>("id")?;
    LAYOUT.with_borrow_mut(|layout| layout.parts.push((layout.plain.len(), id)));
    Ok("")
}

fn ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn ident_byte(b: u8) -> bool {
    ident_start(b) || b.is_ascii_digit()
}

fn is_part_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(|&b| ident_start(b)) && name.bytes().all(ident_byte)
}

fn next_tag(source: &str) -> Option<usize> {
    source
        .as_bytes()
        .windows(2)
        .position(|pair| matches!(pair, b"{{" | b"{%" | b"{#"))
}

fn skip_string(bytes: &[u8], quote: u8) -> usize {
    let mut i = 1;
    while let Some(&byte) = bytes.get(i) {
        i += 1;
        match byte {
            b'\\' => i += 1,
            byte if byte == quote => return i,
            _ => {}
        }
    }
    bytes.len()
}

fn tag_end(source: &str, closer: &[u8; 2]) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(closer) {
            return Some(i);
        }
        match bytes[i] {
            quote @ (b'\'' | b'"' | b'`') => i += skip_string(&bytes[i..], quote),
            _ => i += 1,
        }
    }
    None
}

fn identifiers(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut i = 0;
    std::iter::from_fn(move || {
        let bytes = source.as_bytes();
        while let Some(&byte) = bytes.get(i) {
            match byte {
                quote @ (b'\'' | b'"' | b'`') => i += skip_string(&bytes[i..], quote),
                b if ident_start(b) => {
                    let start = i;
                    i += bytes[i..].iter().take_while(|&&b| ident_byte(b)).count();
                    return Some((start, &source[start..i]));
                }
                _ => i += 1,
            }
        }
        None
    })
}

fn tag_body(tag: &str) -> &str {
    let tag = tag.strip_prefix('-').unwrap_or(tag);
    tag.strip_suffix('-').unwrap_or(tag).trim_ascii()
}

fn skip_raw(source: &str) -> Result<usize> {
    for (start, _) in source.match_indices("{%") {
        let tail = &source[start + 2..];
        let body = tail.strip_prefix('-').unwrap_or(tail).trim_ascii_start();
        if let Some(tail) = body.strip_prefix("endraw") {
            let tail = tail.trim_ascii_start();
            if let Some(rest) = tail.strip_prefix("%}").or_else(|| tail.strip_prefix("-%}")) {
                return Ok(source.len() - rest.len());
            }
        }
    }
    bail!("unclosed Tera raw block")
}

fn rewrite_layout<'a>(source: &'a str, ids: &HashMap<String, usize>) -> Result<Cow<'a, str>> {
    if !source.contains("parts") && !source.contains(EMIT_PART) {
        return Ok(Cow::Borrowed(source));
    }
    let mut out = String::new();
    let mut copied = 0;
    let mut scanned = 0;
    let mut captures: usize = 0;
    while let Some(start) = next_tag(&source[scanned..]) {
        let start = start + scanned;
        let tail = &source[start + 2..];
        let kind = source.as_bytes()[start + 1];
        if kind == b'#' {
            scanned = start + 4 + tail.find("#}").context("unclosed Tera comment")?;
            continue;
        }
        let closer = if kind == b'{' { b"}}" } else { b"%}" };
        let end = tag_end(tail, closer).context("unclosed Tera tag")?;
        let tag = &tail[..end];
        let body = tag_body(tag);
        scanned = start + 4 + end;
        if kind == b'%' && body == "raw" {
            scanned += skip_raw(&source[scanned..])?;
            continue;
        }

        let mut uses_parts = false;
        for (offset, ident) in identifiers(body) {
            ensure!(ident != EMIT_PART, "reserved identifier {EMIT_PART}");
            uses_parts |= ident == "parts" && !body[..offset].trim_ascii_end().ends_with('.');
        }
        if uses_parts {
            let name = body
                .split_once('.')
                .filter(|(root, _)| kind == b'{' && root.trim_ascii() == "parts")
                .map(|(_, name)| name.trim_ascii())
                .filter(|name| is_part_name(name))
                .with_context(|| {
                    format!("expected a direct {{{{ parts.name }}}} interpolation, got {body:?}")
                })?;
            let id = ids
                .get(name)
                .with_context(|| format!("unknown display part {name:?}"))?;
            ensure!(
                captures == 0,
                "display part {name:?} must be emitted directly, not inside a Tera capture, block, or component"
            );
            out.push_str(&source[copied..start + 2]);
            if tag.starts_with('-') {
                out.push('-');
            }
            write!(out, " {EMIT_PART}(id={id}) ").unwrap();
            if tag.ends_with('-') {
                out.push('-');
            }
            out.push_str("}}");
            copied = scanned;
        } else if kind == b'%' {
            // These constructs may evaluate their body into an intermediate
            // buffer instead of writing it directly to the output stream.
            if body.starts_with("</") {
                captures = captures.saturating_sub(1);
            } else if body.starts_with('<') {
                captures += 1;
            } else {
                let keyword = body.split_ascii_whitespace().next().unwrap_or_default();
                match keyword {
                    "block" | "component" | "filter" => captures += 1,
                    "set" | "set_global"
                        if body
                            .split_once('=')
                            .is_none_or(|(target, _)| target.contains('|')) =>
                    {
                        captures += 1;
                    }
                    "endblock" | "endcomponent" | "endfilter" | "endset" => {
                        captures = captures.saturating_sub(1);
                    }
                    _ => {}
                }
            }
        }
    }
    if copied == 0 {
        Ok(Cow::Borrowed(source))
    } else {
        out.push_str(&source[copied..]);
        Ok(Cow::Owned(out))
    }
}
