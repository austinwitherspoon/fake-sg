//! Render JSON request values the way the source server's Ruby `pp` does.
//!
//! Shotgun fault messages echo request values with Ruby's `pretty_inspect`,
//! which wraps nested hashes and arrays at 79 columns. This module ports the
//! layout algorithm from Ruby's `prettyprint` library so echoed values match
//! the source text exactly, including where long values are split.

use std::collections::VecDeque;

use serde_json::Value;

/// Ruby's default `pretty_inspect` width when output is not a terminal.
const WIDTH: usize = 79;

/// One pending piece of output: literal text or an optional line break.
enum Item {
    /// Literal text and its width in characters.
    Text(String, usize),
    /// A space that may become a newline, with its indent and owning group.
    Breakable { indent: usize, group: usize },
}

/// Track whether a layout group has been split across lines.
struct Group {
    /// Nesting depth used to break outer groups before inner groups.
    depth: usize,
    /// Number of this group's line-break candidates still buffered.
    pending: usize,
    /// Whether this group's breakables now render as newlines.
    broken: bool,
}

/// Port of Ruby's `PrettyPrint` layout engine for a single rendering.
struct Printer {
    output: String,
    output_width: usize,
    buffer_width: usize,
    buffer: VecDeque<Item>,
    groups: Vec<Group>,
    stack: Vec<usize>,
    queue: Vec<Vec<usize>>,
    indent: usize,
}

impl Printer {
    /// Start a printer with Ruby's root group already queued.
    fn new() -> Self {
        let mut printer = Self {
            output: String::new(),
            output_width: 0,
            buffer_width: 0,
            buffer: VecDeque::new(),
            groups: vec![Group {
                depth: 0,
                pending: 0,
                broken: false,
            }],
            stack: vec![0],
            queue: Vec::new(),
            indent: 0,
        };
        printer.enqueue(0);
        printer
    }

    /// Queue a group by depth so the outermost unbroken group breaks first.
    fn enqueue(&mut self, group: usize) {
        let depth = self.groups[group].depth;
        while self.queue.len() <= depth {
            self.queue.push(Vec::new());
        }
        self.queue[depth].push(group);
    }

    /// Remove a group that no longer has buffered breakables.
    fn dequeue_group(&mut self, group: usize) {
        let depth = self.groups[group].depth;
        if let Some(groups) = self.queue.get_mut(depth) {
            groups.retain(|existing| *existing != group);
        }
    }

    /// Choose and mark the next group to split, matching Ruby's queue order.
    fn next_break(&mut self) -> Option<usize> {
        for depth in 0..self.queue.len() {
            let groups = &mut self.queue[depth];
            for index in (0..groups.len()).rev() {
                let group = groups[index];
                if self.groups[group].pending > 0 {
                    groups.remove(index);
                    self.groups[group].broken = true;
                    return Some(group);
                }
            }
            for group in std::mem::take(groups) {
                self.groups[group].broken = true;
            }
        }
        None
    }

    /// Write one buffered item and update the output column.
    fn emit(&mut self, item: Item) {
        match item {
            Item::Text(text, width) => {
                self.output.push_str(&text);
                self.output_width += width;
            }
            Item::Breakable { indent, group } => {
                self.groups[group].pending -= 1;
                if self.groups[group].broken {
                    self.output.push('\n');
                    self.output.push_str(&" ".repeat(indent));
                    self.output_width = indent;
                } else {
                    if self.groups[group].pending == 0 {
                        self.dequeue_group(group);
                    }
                    self.output.push(' ');
                    self.output_width += 1;
                }
            }
        }
    }

    /// Return the width an item contributed to the buffer.
    fn item_width(item: &Item) -> usize {
        match item {
            Item::Text(_, width) => *width,
            Item::Breakable { .. } => 1,
        }
    }

    /// Split outer groups until the buffered line fits within the width.
    fn break_outmost_groups(&mut self) {
        while WIDTH < self.output_width + self.buffer_width {
            let Some(group) = self.next_break() else {
                return;
            };
            while self.groups[group].pending > 0 {
                let Some(item) = self.buffer.pop_front() else {
                    break;
                };
                self.buffer_width -= Self::item_width(&item);
                self.emit(item);
            }
            while matches!(self.buffer.front(), Some(Item::Text(..))) {
                let item = self.buffer.pop_front().expect("front item exists");
                self.buffer_width -= Self::item_width(&item);
                self.emit(item);
            }
        }
    }

    /// Add literal text, buffering it while earlier breaks are undecided.
    fn text(&mut self, text: &str) {
        let width = text.chars().count();
        if self.buffer.is_empty() {
            self.output.push_str(text);
            self.output_width += width;
            return;
        }
        if let Some(Item::Text(existing, existing_width)) = self.buffer.back_mut() {
            existing.push_str(text);
            *existing_width += width;
        } else {
            self.buffer.push_back(Item::Text(text.to_owned(), width));
        }
        self.buffer_width += width;
        self.break_outmost_groups();
    }

    /// Add a space that becomes an indented newline if its group breaks.
    fn breakable(&mut self) {
        let group = *self.stack.last().expect("root group exists");
        if self.groups[group].broken {
            self.flush();
            self.output.push('\n');
            self.output.push_str(&" ".repeat(self.indent));
            self.output_width = self.indent;
            self.buffer_width = 0;
        } else {
            self.groups[group].pending += 1;
            self.buffer.push_back(Item::Breakable {
                indent: self.indent,
                group,
            });
            self.buffer_width += 1;
            self.break_outmost_groups();
        }
    }

    /// Lay out nested content in its own group with extra indentation.
    fn group(&mut self, indent: usize, open: &str, close: &str, body: impl FnOnce(&mut Self)) {
        self.text(open);
        let depth = self.groups[*self.stack.last().expect("root group exists")].depth + 1;
        let group = self.groups.len();
        self.groups.push(Group {
            depth,
            pending: 0,
            broken: false,
        });
        self.stack.push(group);
        self.enqueue(group);
        self.indent += indent;
        body(self);
        self.indent -= indent;
        self.stack.pop();
        if self.groups[group].pending == 0 {
            self.dequeue_group(group);
        }
        self.text(close);
    }

    /// Write all remaining buffered items.
    fn flush(&mut self) {
        while let Some(item) = self.buffer.pop_front() {
            self.emit(item);
        }
        self.buffer_width = 0;
    }

    /// Print a comma-separated sequence the way Ruby's `seplist` does.
    fn list<T>(&mut self, items: impl IntoIterator<Item = T>, mut each: impl FnMut(&mut Self, T)) {
        for (index, item) in items.into_iter().enumerate() {
            if index > 0 {
                self.text(",");
                self.breakable();
            }
            each(self, item);
        }
    }

    /// Print one JSON value using Ruby's object layout.
    fn value(&mut self, value: &Value) {
        match value {
            Value::Array(values) => self.group(1, "[", "]", |printer| {
                printer.list(values, Self::value);
            }),
            Value::Object(object) => self.group(1, "{", "}", |printer| {
                printer.list(object, |printer, (key, value)| {
                    printer.group(0, "", "", |printer| {
                        printer.text(&inspect_string(key));
                        printer.text(" ");
                        printer.text("=>");
                        printer.group(1, "", "", |printer| {
                            printer.breakable();
                            printer.value(value);
                        });
                    });
                });
            }),
            _ => self.text(&inspect_scalar(value)),
        }
    }

    /// Finish the layout and return the rendered text.
    fn finish(mut self) -> String {
        self.flush();
        self.output
    }
}

/// Render a value exactly like the source's Ruby `pretty_inspect`, without its final newline.
pub(super) fn pretty(value: &Value) -> String {
    let mut printer = Printer::new();
    printer.value(value);
    printer.finish()
}

/// Render a value on one line like Ruby's `inspect`, which never wraps long values.
pub(crate) fn inspect(value: &Value) -> String {
    match value {
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(inspect).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(object) => format!(
            "{{{}}}",
            object
                .iter()
                .map(|(key, value)| format!("{} => {}", inspect_string(key), inspect(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => inspect_scalar(value),
    }
}

/// Return the Ruby class name the source reports for a JSON value, such as `NilClass`.
pub(crate) fn class_name(value: &Value) -> &'static str {
    super::write::ruby_class(value)
}

/// Render a value like Ruby's `to_s`: strings are bare, `nil` is empty, and the rest inspect.
pub(crate) fn to_s(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        _ => inspect(value),
    }
}

/// Describe the receiver of a Ruby `NoMethodError`, such as `nil` or `an instance of Integer`.
pub(super) fn receiver(value: &Value) -> String {
    match value {
        Value::Null => "nil".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) if is_integer(number) => "an instance of Integer".to_owned(),
        Value::Number(_) => "an instance of Float".to_owned(),
        Value::String(_) => "an instance of String".to_owned(),
        Value::Array(_) => "an instance of Array".to_owned(),
        Value::Object(_) => "an instance of Hash".to_owned(),
    }
}

/// Render a Ruby array of bare constant names, such as accepted class names.
pub(super) fn pretty_names(names: &[&str]) -> String {
    let mut printer = Printer::new();
    printer.group(1, "[", "]", |printer| {
        printer.list(names, |printer, name| printer.text(name));
    });
    printer.finish()
}

/// Render a list of strings as a Ruby array of quoted strings.
pub(super) fn pretty_strings<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    pretty(&Value::Array(
        values
            .into_iter()
            .map(|value| Value::String(value.to_owned()))
            .collect(),
    ))
}

/// Check whether the JSON text of a number decodes to a Ruby Integer.
pub(super) fn is_integer(number: &serde_json::Number) -> bool {
    !number.to_string().contains(['.', 'e', 'E'])
}

/// Render a non-container JSON value with Ruby's `inspect`.
fn inspect_scalar(value: &Value) -> String {
    match value {
        Value::Null => "nil".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) if is_integer(number) => number.to_string(),
        Value::Number(number) => number
            .as_f64()
            .map_or_else(|| number.to_string(), inspect_float),
        Value::String(text) => inspect_string(text),
        Value::Array(_) | Value::Object(_) => unreachable!("containers use the layout engine"),
    }
}

/// Format a float like Ruby's `Float#to_s`, using its scientific thresholds.
pub(super) fn inspect_float(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific notation has an exponent");
    let exponent: i32 = exponent.parse().expect("valid float exponent");
    if (-4..16).contains(&exponent) {
        let plain = value.to_string();
        if plain.contains('.') {
            plain
        } else {
            format!("{plain}.0")
        }
    } else {
        let mantissa = if mantissa.contains('.') {
            mantissa.to_owned()
        } else {
            format!("{mantissa}.0")
        };
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exponent.abs())
    }
}

/// Quote a string with Ruby's UTF-8 `String#inspect` escapes.
pub(super) fn inspect_string(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + 2);
    output.push('"');
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{0c}' => output.push_str("\\f"),
            '\u{0b}' => output.push_str("\\v"),
            '\u{08}' => output.push_str("\\b"),
            '\u{07}' => output.push_str("\\a"),
            '\u{1b}' => output.push_str("\\e"),
            '#' if matches!(chars.peek(), Some('{' | '$' | '@')) => output.push_str("\\#"),
            character if character.is_control() => {
                output.push_str(&format!("\\u{:04X}", u32::from(character)));
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

#[cfg(test)]
mod tests {
    //! Check the port against layouts captured from the source server.

    use serde_json::json;

    use super::*;

    /// Render one-line `inspect`, bare `to_s`, and `NoMethodError` receivers like Ruby.
    #[test]
    fn inspect_to_s_and_receiver() {
        let value = json!({"a": [1, "b", null, true], "c": 1.5});
        assert_eq!(
            inspect(&value),
            r#"{"a" => [1, "b", nil, true], "c" => 1.5}"#
        );
        assert_eq!(to_s(&json!("text")), "text");
        assert_eq!(to_s(&json!(null)), "");
        assert_eq!(to_s(&json!([1])), "[1]");
        assert_eq!(receiver(&json!(null)), "nil");
        assert_eq!(receiver(&json!(3)), "an instance of Integer");
        assert_eq!(receiver(&json!(3.5)), "an instance of Float");
        assert_eq!(receiver(&json!({})), "an instance of Hash");
    }

    /// Keep short hashes on one line.
    #[test]
    fn compact_hash() {
        assert_eq!(
            pretty(&json!({"type": "HumanUser", "id": "24"})),
            r#"{"type" => "HumanUser", "id" => "24"}"#
        );
    }

    /// Split long nested hashes like the source's multi-entity type fault.
    #[test]
    fn nested_hash_layout() {
        let value = json!({
            "id": 1324,
            "project": {"id": 503, "name": "fake-sg-crud-probe-0123456789abcdef0123456789abcdef", "type": "Project"},
            "code": "probe shot",
            "type": "Shot",
        });
        assert_eq!(
            pretty(&value),
            "{\"id\" => 1324,\n \"project\" =>\n  {\"id\" => 503,\n   \"name\" => \"fake-sg-crud-probe-0123456789abcdef0123456789abcdef\",\n   \"type\" => \"Project\"},\n \"code\" => \"probe shot\",\n \"type\" => \"Shot\"}"
        );
    }

    /// Split long class-name arrays one entry per line.
    #[test]
    fn class_name_layout() {
        assert_eq!(
            pretty_names(&[
                "Hash",
                "ActiveSupport::HashWithIndifferentAccess",
                "ActionDispatch::Http::Parameters",
                "ActionDispatch::Http::ParamsHashWithIndifferentAccess",
                "NilClass",
            ]),
            "[Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n NilClass]"
        );
    }

    /// Match Ruby float and string formatting.
    #[test]
    fn scalars() {
        assert_eq!(inspect_float(1.5), "1.5");
        assert_eq!(inspect_float(1.0), "1.0");
        assert_eq!(inspect_float(1e20), "1.0e+20");
        assert_eq!(inspect_float(0.0001), "0.0001");
        assert_eq!(inspect_float(0.00001), "1.0e-05");
        assert_eq!(inspect_string("a\"b#{c}\u{1}"), "\"a\\\"b\\#{c}\\u0001\"");
    }
}
