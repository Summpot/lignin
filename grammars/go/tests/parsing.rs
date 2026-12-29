use lignin_lang_go::{ast, parse_go};

const SAMPLES: &[&str] = &[
    "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hello\")\n}\n",
    "package auth\n\nimport (\n\t\"os\"\n\t\"io\"\n)\n\nfunc ReadConfig(path string) error {\n\tf, err := os.Open(path)\n\tif err != nil {\n\t\treturn err\n\t}\n\tdefer f.Close()\n\t_ = io.EOF\n\treturn nil\n}\n",
    "package gen\n\nfunc Map[T any, U any](xs []T, fn func(T) U) []U {\n\treturn nil\n}\n",
    "package cf\n\nfunc Loops(cond bool) {\n\tif cond {\n\t\tdefer func() {}()\n\t}\n\tfor {\n\t\tbreak\n\t}\n}\n",
    "package sw\n\nfunc SwitchTest(x int) int {\n\tswitch x {\n\tcase 1:\n\t\tfallthrough\n\tcase 2:\n\t\treturn 20\n\tdefault:\n\t\treturn 0\n\t}\n}\n",
];

#[test]
fn parses_real_go_samples_lossless_zero_diags() {
    for (i, src) in SAMPLES.iter().enumerate() {
        let tree = parse_go(src);
        assert_eq!(
            tree.live_root.text(ast::static_token_text),
            *src,
            "sample {i} lossless round-trip failed"
        );
        assert!(
            tree.diagnostics.is_empty(),
            "sample {i} had diagnostics: {:?}",
            tree.diagnostics
        );
    }
}

#[test]
fn go_boundary_erasure_isolates_skeleton_digest() {
    let a = "package p\nfunc foo() {\n\tx := 1\n}\n";
    let b = "package p\nfunc foo() {\n\ty := 2\n\tz := y + 3\n}\n";
    let ta = parse_go(a);
    let tb = parse_go(b);
    assert_eq!(
        ta.erased_skeleton.arena.structural_digest,
        tb.erased_skeleton.arena.structural_digest
    );
    assert!(!ta.boundaries.entries.is_empty());
}

#[test]
fn go_truncation_always_terminates_and_is_lossless() {
    let full = "package p\nfunc f(x int) int {\n\tif x > 0 {\n\t\treturn x\n\t}\n\treturn 0\n}\n";
    for end in 0..=full.len() {
        if !full.is_char_boundary(end) {
            continue;
        }
        let prefix = &full[..end];
        let tree = parse_go(prefix);
        assert_eq!(
            tree.live_root.text(ast::static_token_text),
            prefix,
            "lossless failed at prefix len {end}"
        );
    }
}
