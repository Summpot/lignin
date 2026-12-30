//! Controlled, reversible edits. The input buffers and byte/point coordinates
//! are constructed outside both timers.
use lignin_base::{TextRange, TextSize};
use lignin_syntax::TextEdit;
use tree_sitter::{InputEdit, Point};

pub struct Edit {
    pub lignin: TextEdit,
    pub ts: InputEdit,
}

pub struct Change {
    pub edited: String,
    pub forward: Edit,
    pub reverse: Edit,
}

pub struct Fixture {
    pub source: String,
    pub values: Vec<Change>,
    pub tails: Vec<Change>,
    pub item: Change,
}

fn point(text: &str, at: usize) -> Point {
    let prefix = &text[..at];
    Point::new(
        prefix.bytes().filter(|&b| b == b'\n').count(),
        prefix.rsplit('\n').next().unwrap().len(),
    )
}

impl Edit {
    fn new(before: &str, after: &str, start: usize, old_end: usize, new_end: usize) -> Self {
        Self {
            lignin: TextEdit {
                range: TextRange::new(TextSize(start as u32), TextSize(old_end as u32)),
                replacement: after[start..new_end].into(),
            },
            ts: InputEdit {
                start_byte: start,
                old_end_byte: old_end,
                new_end_byte: new_end,
                start_position: point(before, start),
                old_end_position: point(before, old_end),
                new_end_position: point(after, new_end),
            },
        }
    }
}

impl Change {
    pub fn steps<'a>(&'a self, source: &'a str) -> [(&'a Edit, &'a str); 2] {
        [
            (&self.forward, self.edited.as_str()),
            (&self.reverse, source),
        ]
    }

    fn new(source: &str, at: usize, len: usize, replacement: &str) -> Self {
        let old_end = at + len;
        let new_end = at + replacement.len();
        let mut edited = source.to_owned();
        edited.replace_range(at..old_end, replacement);
        let forward = Edit::new(source, &edited, at, old_end, new_end);
        let reverse = Edit::new(&edited, source, at, new_end, old_end);
        Self {
            edited,
            forward,
            reverse,
        }
    }
}

// One repeated unit per grammar. Keep the edit inside a body when there is one.
// A separate separator makes inserting a complete JSON element unambiguous.
fn template(language: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    match language {
        "go" => (
            "package example\n\n",
            "\n\n",
            "\n",
            "func total$id(price int, count int) int {\n\tif count <= 0 {\n\t\treturn 0\n\t}\n\treturn price*count + $value\n}",
        ),
        "python" => (
            "",
            "\n\n",
            "\n",
            "def total$id(price: int, count: int) -> int:\n    if count <= 0:\n        return 0\n    return price * count + $value",
        ),
        "javascript" => (
            "",
            "\n\n",
            "\n",
            "export function total$id(price, count) {\n  if (count <= 0) return 0;\n  return price * count + $value;\n}",
        ),
        "typescript" => (
            "",
            "\n\n",
            "\n",
            "export function total$id<T extends number>(price: T, count: number): number {\n  if (count <= 0) return 0;\n  return price * count + $value;\n}",
        ),
        "tsx" => (
            "",
            "\n\n",
            "\n",
            "export function Total$id({price, count}: Props) {\n  return <span>{price * count + $value}</span>;\n}",
        ),
        "c" => (
            "",
            "\n\n",
            "\n",
            "int total$id(int price, int count) {\n    if (count <= 0) return 0;\n    return price * count + $value;\n}",
        ),
        "cpp" => (
            "",
            "\n\n",
            "\n",
            "template<class T> T total$id(T price, int count) {\n    if (count <= 0) return T{};\n    return price * count + $value;\n}",
        ),
        "csharp" => (
            "class Invoice {\n",
            "\n\n",
            "\n}\n",
            "  public int Total$id(int price, int count) {\n    if (count <= 0) return 0;\n    return price * count + $value;\n  }",
        ),
        "java" => (
            "class Invoice {\n",
            "\n\n",
            "\n}\n",
            "  int total$id(int price, int count) {\n    if (count <= 0) return 0;\n    return price * count + $value;\n  }",
        ),
        "rust" => (
            "",
            "\n\n",
            "\n",
            "pub fn total_$id(price: u32, count: u32) -> u32 {\n    if count == 0 { return 0; }\n    price * count + $value\n}",
        ),
        "json" => (
            "[\n",
            ",\n",
            "\n]\n",
            r#"  {"id": $id, "name": "item $id", "active": true, "prices": [15, $value, 89], "tags": ["sale", "new"]}"#,
        ),
        "html" => (
            "<!doctype html>\n<main>\n",
            "\n",
            "\n</main>\n",
            r#"  <article id="item-$id"><h2>Item $id</h2><p>Price &amp; tax <strong>$value</strong></p></article>"#,
        ),
        "css" => (
            "",
            "\n\n",
            "\n",
            ".item-$id:hover, .item-$id:focus {\n  color: var(--price, #345);\n  padding: $valuepx 1em;\n  display: block;\n}",
        ),
        "bash" => (
            "",
            "\n\n",
            "\n",
            "total$id() {\n  local price=$1 count=$2\n  if [[ $count -gt 0 ]]; then echo $((price * count + $value)); fi\n}",
        ),
        "ruby" => (
            "",
            "\n\n",
            "\n",
            "def total$id(price, count)\n  return 0 if count <= 0\n  price * count + $value\nend",
        ),
        "php" => (
            "<?php\n",
            "\n\n",
            "\n",
            "function total$id(int $price, int $count): int {\n    if ($count <= 0) return 0;\n    return $price * $count + $value;\n}",
        ),
        "julia" => (
            "",
            "\n\n",
            "\n",
            "function total$id(price::Int, count::Int)\n    if count <= 0\n        return 0\n    end\n    return price * count + $value\nend",
        ),
        "regex" => ("", "|\n", "\n", "(?:item$id-[a-zA-Z]+[0-9]{2,5}-$value)"),
        "jsdoc" => (
            "/**\n",
            "\n",
            "\n */\n",
            " * @param {number} price$id - Unit price in cents. Default is $value.",
        ),
        "embedded_template" => (
            "",
            "\n",
            "\n",
            "<article id=\"item-$id\"><% if price %><%= price + $value %><% end %></article>",
        ),
        "ql" => (
            "",
            "\n\n",
            "\n",
            "int total$id(int price, int qty) {\n  qty > 0 and result = price * qty + $value\n}",
        ),
        "ql_dbscheme" => (
            "",
            "\n\n",
            "\n",
            "invoice$id(\n  unique int id: @invoice$id,\n  varchar($value) label: string ref\n);",
        ),
        _ => unreachable!("missing fixture for {language}"),
    }
}

pub fn generate(language: &str, target_bytes: usize) -> Fixture {
    let (begin, sep, end, body) = template(language);
    let render = |i: usize| body.replace("$id", &i.to_string());
    let mut source = begin.to_string();
    let mut starts = Vec::new();
    let mut offsets = Vec::new();
    while source.len() + end.len() < target_bytes || starts.len() < 2 {
        if !starts.is_empty() {
            source.push_str(sep);
        }
        let item = render(starts.len());
        starts.push(source.len());
        offsets.push(source.len() + item.find("$value").unwrap());
        source.push_str(&item.replace("$value", "142"));
    }
    source.push_str(end);
    // Rotate across the file rather than always hitting one hot function.
    let count = offsets.len().min(8);
    // A final digit can coincide with a block boundary, e.g. before a
    // Python dedent. Time this separately from changing the middle digit.
    let edits = |digit: usize| {
        (0..count)
            .map(|i| {
                let at = offsets[(2 * i + 1) * offsets.len() / (2 * count)];
                Change::new(&source, at + digit, 1, "3")
            })
            .collect()
    };
    let extra = render(starts.len()).replace("$value", "142") + sep;
    let item = Change::new(&source, starts[starts.len() / 2], 0, &extra);
    Fixture {
        values: edits(1),
        tails: edits(2),
        source,
        item,
    }
}

#[test]
fn edit_coordinates_count_utf8_bytes_and_reverse_multiline_insertions() {
    let source = "alpha\r\nπ🌿\n";
    let at = source.find('🌿').unwrap();
    let change = Change::new(source, at, 4, "β\n雪");
    assert_eq!(change.forward.ts.start_position, Point::new(1, 2));
    assert_eq!(change.forward.ts.old_end_position, Point::new(1, 6));
    assert_eq!(change.forward.ts.new_end_position, Point::new(2, 3));
    assert_eq!(change.reverse.ts.old_end_position, Point::new(2, 3));
    assert_eq!(change.forward.lignin.apply(source), change.edited);
    assert_eq!(change.reverse.lignin.apply(&change.edited), source);
}
