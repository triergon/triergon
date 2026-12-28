//! Rendering generated Rust arrays with a common line width and indentation.

pub(crate) const WIDTH: usize = 100;

pub(crate) fn docs(out: &mut String, text: &str) {
    out.push('\n');
    for line in text.lines() {
        out.push_str(if line.is_empty() { "///" } else { "/// " });
        out.push_str(line);
        out.push('\n');
    }
}

pub(crate) fn array(
    out: &mut String,
    visibility: &str,
    doc: &str,
    name: &str,
    ty: &str,
    items: impl ExactSizeIterator<Item = impl AsRef<str>>,
) {
    docs(out, doc);
    out.push_str(&format!(
        "{visibility} static {name}: [{ty}; {}] = [",
        items.len()
    ));
    if items.len() != 0 {
        out.push('\n');
        rows(out, items, "    ");
    }
    out.push_str("];\n");
}

pub(crate) fn rows(
    out: &mut String,
    items: impl IntoIterator<Item = impl AsRef<str>>,
    indent: &str,
) {
    let mut row = String::new();
    for item in items {
        let item = item.as_ref();
        if !row.is_empty() && indent.len() + row.len() + item.len() + 2 > WIDTH {
            out.push_str(indent);
            out.push_str(&row);
            out.push('\n');
            row.clear();
        }
        if !row.is_empty() {
            row.push(' ');
        }
        row.push_str(item);
        row.push(',');
    }
    if !row.is_empty() {
        out.push_str(indent);
        out.push_str(&row);
        out.push('\n');
    }
}
