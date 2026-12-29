use lignin_lang_python::{ast, embedded_typeshed_stubs, parse_python};

const SAMPLES: &[&str] = &[
    "import os\nfrom pathlib import Path\n",
    "def add(a: int, b: int) -> int:\n    return a + b\n",
    "class User:\n    def __init__(self, name: str):\n        self.name = name\n    def greet(self) -> str:\n        return self.name\n",
    "def read_all(p):\n    with open(p) as f:\n        data = f.read()\n    return data\n",
    "def safe(x):\n    try:\n        return x + 1\n    except Exception as e:\n        return 0\n    finally:\n        pass\n",
    "def check(x):\n    if x > 0:\n        return 1\n    elif x == 0:\n        return 0\n    else:\n        return -1\n",
];

#[test]
fn parses_real_python_samples_lossless_zero_diags() {
    for (i, src) in SAMPLES.iter().enumerate() {
        let tree = parse_python(src);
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
fn python_boundary_erasure_isolates_skeleton_digest() {
    let a = "def foo(x):\n    return x + 1\n";
    let b = "def foo(x):\n    y = x * 2\n    return y + 99\n";
    let ta = parse_python(a);
    let tb = parse_python(b);
    assert_eq!(
        ta.erased_skeleton.arena.structural_digest,
        tb.erased_skeleton.arena.structural_digest
    );
    assert!(!ta.boundaries.entries.is_empty());
}

#[test]
fn python_truncation_always_terminates_and_is_lossless() {
    let full =
        "class A:\n    def f(self, x):\n        if x:\n            return x\n        return 0\n";
    for end in 0..=full.len() {
        if !full.is_char_boundary(end) {
            continue;
        }
        let prefix = &full[..end];
        let tree = parse_python(prefix);
        assert_eq!(
            tree.live_root.text(ast::static_token_text),
            prefix,
            "lossless failed at prefix len {end}"
        );
    }
}

#[test]
fn embedded_typeshed_contains_core_stubs_and_parses_cleanly() {
    let stubs = embedded_typeshed_stubs();
    assert!(stubs.len() >= 16);
    assert!(stubs.iter().any(|(name, _)| *name == "builtins.pyi"));
    assert!(stubs.iter().any(|(name, _)| *name == "os.pyi"));
    assert!(stubs.iter().any(|(name, _)| *name == "io.pyi"));
    assert!(stubs.iter().any(|(name, _)| *name == "asyncio.pyi"));
    for (name, src) in stubs {
        let tree = parse_python(src);
        assert_eq!(
            tree.live_root.text(ast::static_token_text),
            *src,
            "typeshed stub {name} lossless failed"
        );
        assert!(
            tree.diagnostics.is_empty(),
            "typeshed stub {name} had parse diagnostics: {:?}",
            tree.diagnostics
        );
    }
}
