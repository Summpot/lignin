use lignin_base::{TextRange, TextSize};
use lignin_lang_bash::{
    BashLanguage, ast, ast::static_token_text as text, parse_bash, parse_bash_root,
};
use lignin_std::StaticSyntaxLanguage;
use lignin_syntax::{BoundaryReuseCtx, TextEdit};

const SOURCE: &str = "printf \"%s\\n\" \"${name:-guest}\" | tr a-z A-Z | sort\n";

#[test]
fn accepts_complete_inputs_losslessly() {
    for source in [
        SOURCE,
        "cat <<EOF\nhello ${USER:-guest}\nEOF\necho done\n",
        "greet() { local name=${1:-guest}; echo \"$name\"; }\n",
    ] {
        let tree = parse_bash(source);
        assert!(
            tree.diagnostics.is_empty(),
            "{source:?} -> {:?}",
            tree.diagnostics
        );
        assert!(!tree.is_incomplete(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn pipeline_preserves_each_command() {
    let root = parse_bash_root(SOURCE).unwrap();
    let ast::Stmt::ListStmt(list) = root.statements().next().unwrap().unwrap() else {
        panic!("command list")
    };
    let pipeline = list.first().unwrap();
    assert!(matches!(
        pipeline.first(),
        Ok(ast::Command::SimpleCommand(_))
    ));
    assert_eq!(pipeline.rest().len(), 2);
    for pipe in pipeline.rest() {
        let pipe = pipe.unwrap();
        assert_eq!(pipe.operator().unwrap().text(text), "|");
        assert!(matches!(pipe.command(), Ok(ast::Command::SimpleCommand(_))));
    }
}

#[test]
fn malformed_inputs_are_diagnosed_losslessly() {
    for source in ["if true; then echo ok\n", "echo \"${name:-"] {
        let tree = parse_bash(source);
        assert!(!tree.diagnostics.is_empty(), "{source:?}");
        assert_eq!(tree.live_root.text(text), source);
    }
}

#[test]
fn edited_parse_matches_fresh_tree() {
    let before = parse_bash(SOURCE);
    let (at, old) = SOURCE.match_indices("guest").next().unwrap();
    let edit = TextEdit {
        range: TextRange::new(TextSize(at as u32), TextSize((at + old.len()) as u32)),
        replacement: "anonymous".into(),
    };
    let changed = edit.apply(SOURCE);
    let reuse = BoundaryReuseCtx::new(&before, edit.range, edit.delta_bytes()).unwrap();
    let actual = BashLanguage::parse_file(&changed, Some(&reuse));
    let fresh = parse_bash(&changed);
    assert!(fresh.diagnostics.is_empty(), "{:?}", fresh.diagnostics);
    assert!(actual.diagnostics.is_empty(), "{:?}", actual.diagnostics);
    assert_eq!(actual.live_root.text(text), changed);
    assert_eq!(
        actual.live_root.arena.structural_digest,
        fresh.live_root.arena.structural_digest
    );
}
