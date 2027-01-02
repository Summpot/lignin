//! Differential checks of lexer acceleration against single-scalar DFA steps.
use std::collections::{BTreeSet, VecDeque};

use lignin_grammar_ir::{
    CompiledDfa,
    runtime::{Lexer, ParserTables},
};
use lignin_grammar_lower::regex_dfa::DfaBuilder;
use lignin_syntax::dfa::{self, Plan};

fn transition(dfa: &CompiledDfa, state: usize, ch: char) -> u16 {
    if ch.is_ascii() {
        dfa.states[state][ch as usize]
    } else {
        dfa.next_unicode(state, ch)
    }
}

fn scalar(dfa: &CompiledDfa, source: &str, pos: usize) -> (u16, usize, usize) {
    let mut state = 0;
    let mut last = (0, pos);
    let mut through = pos;
    for ch in source[pos..].chars() {
        let next = transition(dfa, state, ch);
        if next == u16::MAX {
            break;
        }
        state = next as usize;
        through += ch.len_utf8();
        if dfa.accept[state] != u16::MAX {
            last = (dfa.accept[state], through);
        }
    }
    (last.0, last.1, through)
}

#[test]
fn all_bundled_modes_match_scalar_dfa_including_lookahead() {
    let root = crate::repo_root();
    for name in crate::grammar_packages(&root).unwrap() {
        let (path, _) = crate::grammar_paths(&root, &name);
        let grammar =
            lignin_codegen::lower_source(&crate::read_source(&path), Some(&path)).unwrap();
        for mode in &grammar.compiled.modes {
            let dfa = &mode.dfa;
            let plan = Plan::new(&dfa.states, &dfa.accept, |s| dfa.unicode_edges(s));
            let check = |s: &str| {
                let pos = 'π'.len_utf8();
                let actual = dfa::scan(
                    s,
                    pos,
                    &dfa.states,
                    &plan.states,
                    &plan.scans,
                    |state, ch| dfa.next_unicode(state, ch),
                );
                assert_eq!(actual, scalar(dfa, s, pos), "{name}/{} {s:?}", mode.name);
            };
            // Find a shortest prefix reaching each state. Check every
            // outgoing edge and replay long runs through each self-loop.
            let alphabet: BTreeSet<_> = (0..128u8)
                .map(char::from)
                // Cover every populated general-category and XID intersection.
                .chain(['Ⅳ', '\u{301}', '🍎', 'Ω', 'λ', '中', 'ำ', '\u{37a}', '٣'])
                .chain(dfa.unicode_next.keys().map(|&(_, ch)| ch))
                .collect();
            let mut queue = VecDeque::from([(0usize, String::from("π"))]);
            let mut seen = vec![false; dfa.states.len()];
            seen[0] = true;
            while let Some((state, mut prefix)) = queue.pop_front() {
                check(&prefix);
                for &ch in &alphabet {
                    let next = transition(dfa, state, ch) as usize;
                    let len = prefix.len();
                    prefix.push(ch);
                    check(&prefix);
                    if next == state {
                        prefix.extend(std::iter::repeat_n(ch, 65));
                        prefix.push_str("_\"\\\r\nλ\u{2028}");
                        check(&prefix);
                    } else if next < seen.len() && !seen[next] {
                        seen[next] = true;
                        queue.push_back((next, prefix.clone()));
                    }
                    prefix.truncate(len);
                }
            }
            assert!(seen.into_iter().all(|s| s), "{name}/{}", mode.name);
        }
    }
}

#[test]
fn skips_preserve_earlier_acceptance_and_exact_unicode_stops() {
    let mut b = DfaBuilder::new();
    b.add_literal("\"", 0, 1);
    b.add_regex(r#""([^"\\]|\\.)*""#, 1, 2).unwrap();
    b.add_regex(r"[0-9]+([Ee][+-]?[0-9]+)?", 2, 3).unwrap();
    b.add_regex(r"//[^\r\n\u{2028}\u{2029}]*", 3, 4).unwrap();
    let dfa = b.build().unwrap();
    let plan = Plan::new(&dfa.states, &dfa.accept, |s| dfa.unicode_edges(s));
    let check = |source: &str, expected| {
        let got = dfa::scan(
            source,
            0,
            &dfa.states,
            &plan.states,
            &plan.scans,
            |state, ch| dfa.next_unicode(state, ch),
        );
        assert_eq!(got, expected);
        assert_eq!(got, scalar(&dfa, source, 0));
    };
    let s = format!("\"{}\\", "abc\\\"中".repeat(128));
    check(&s, (1, 1, s.len()));
    check(&format!("{s}x\"!"), (2, s.len() + 2, s.len() + 2));
    check("1E+!", (3, 1, 3));
    check("1E", (3, 1, 2));
    check(&format!("{}e-", "7".repeat(512)), (3, 512, 514));
    // The euro sign shares its UTF-8 lead byte with both line separators.
    let comment = format!("//{}€{}", "中".repeat(128), "x".repeat(128));
    for stop in ['\u{2028}', '\u{2029}', '\n', '\r'] {
        check(
            &format!("{comment}{stop}text"),
            (4, comment.len(), comment.len()),
        );
    }
}

#[test]
fn unrestricted_loops_and_distinct_utf8_leads_use_byte_scans() {
    let mut b = DfaBuilder::new();
    b.add_regex(r"a[\s\S]*", 0, 1).unwrap();
    b.add_regex(r"b[^λ中\n]*", 1, 2).unwrap();
    let dfa = b.build().unwrap();
    let plan = Plan::new(&dfa.states, &dfa.accept, |s| dfa.unicode_edges(s));
    assert!(plan.scans.contains(&dfa::Scan::Rest));
    assert!(
        plan.scans
            .iter()
            .any(|s| matches!(s, dfa::Scan::Until3(..)))
    );
    for source in ["a0\n🍎", "bα丰🐣λ", "bα丰🐣中", "bα丰🐣\n"] {
        let got = dfa::scan(
            source,
            0,
            &dfa.states,
            &plan.states,
            &plan.scans,
            |state, ch| dfa.next_unicode(state, ch),
        );
        assert_eq!(got, scalar(&dfa, source, 0));
    }
}

#[test]
fn serialized_scalar_overrides_must_be_valid_transitions() {
    let g = lignin_codegen::lower_source(
        r#"(grammar test (lexer (mode default (token NUM #rx"[0-9]+"))) (node File NUM))"#,
        None,
    )
    .unwrap();
    let mut tables = ParserTables::from_lir(&g.lir, Some(&g.compiled));
    let n = tables.mode_dfas[0].states.len() as u16;
    for (state, ch, edge) in [(0, 'a', 1), (n, 'λ', 1), (0, 'λ', n)] {
        tables.mode_dfas[0].unicode_next.insert((state, ch), edge);
        assert!(ParserTables::decode(&tables.encode().unwrap()).is_err());
        tables.mode_dfas[0].unicode_next.clear();
    }
}

#[test]
fn delimiter_filter_keeps_overlapping_unicode_and_empty_prefixes() {
    use lignin_grammar_lower::regex_dfa::lower_delimited;

    let mut b = DfaBuilder::new();
    b.add_regex(r"[a-z]+", 0, 1).unwrap();
    let dfa = b.build().unwrap();
    let rules = vec![
        (2, lower_delimited("r(#*)\"", "\"$1", false).unwrap()),
        (3, lower_delimited("rx[", "]", false).unwrap()),
        (4, lower_delimited("「", "」", true).unwrap()),
    ];
    let lexer = Lexer::new(vec![dfa.clone()], vec![rules]);
    let source = "let「中「文」」rx[x]r#\"🦀\"#";
    let tokens = lexer.raw_tokens(source);
    let items = tokens
        .iter()
        .map(|t| (t.kind, &source[t.range.clone()]))
        .collect::<Vec<_>>();
    assert_eq!(
        items,
        [
            (1, "let"),
            (4, "「中「文」」"),
            (3, "rx[x]"),
            (2, "r#\"🦀\"#")
        ]
    );
    assert_eq!(lexer.scan("rust", 0, 0), (1, 4));
    assert_eq!(lexer.scan("r#", 0, 0), (1, 1));
    assert!(lexer.raw_tokens("").is_empty());

    let counted = lower_delimited("(#*)\"", "\"$1", false).unwrap();
    let lexer = Lexer::new(vec![dfa], vec![vec![(5, counted)]]);
    for text in ["\"a\"", "##\"a\"##"] {
        assert_eq!(lexer.scan(text, 0, 0), (5, text.len()));
    }
}

#[test]
fn loaded_lexer_preserves_priorities_modes_and_numeric_separators() {
    let grammar = r#"(grammar test
        (lexer (trivia WS #rx"[ \t]+" :kind space)
          (mode default (token NUM #rx"[0-9]+") (token SEP "_") (token KEY "if")
              (token NAME #rx"[a-z]+"))
          (mode inner :extends default (token NUM #rx"[0-9_]+") (token OTHER "if")))
        (node File NUM SEP NUM (with-lex-mode inner NUM)))"#;
    let g = lignin_codegen::lower_source(grammar, None).unwrap();
    let tables = ParserTables::from_lir(&g.lir, Some(&g.compiled));
    let decoded = ParserTables::decode(&tables.encode().unwrap()).unwrap();
    assert_eq!(decoded.mode_dfas.len(), 2);
    let lexer = Lexer::new(decoded.mode_dfas, decoded.delimited);
    let kinds = &g.compiled.token_kind_by_name;
    let input = format!("{}_42 1_2", "7".repeat(65));
    assert_eq!(lexer.scan(&input, 0, 0), (kinds["NUM"], 65));
    assert_eq!(lexer.scan(&input, 0, 1), (kinds["NUM"], 68));
    assert_eq!(lexer.scan(&input, 0, 2), (kinds["NUM"], 65));
    assert_eq!(lexer.scan("if", 0, 0), (kinds["KEY"], 2));
    assert_eq!(lexer.scan("if", 0, 1), (kinds["OTHER"], 2));
    assert_eq!(lexer.scan("iff", 0, 1), (kinds["NAME"], 3));
    assert_eq!(lexer.scan("🙃", 0, 0), (0x0FFD, 4));

    let jit = lignin_lir_cranelift::compile_lir_jit(&g.lir, Some(&g.compiled)).unwrap();
    let wasm = lignin_lir_wasm::emit_wasm_module(&g.lir, Some(&g.compiled)).unwrap();
    let j = jit.run(&input, 100_000);
    let (w, _) = lignin_wasm::parser::run_wasm_module(&wasm, &input, 100_000, None).unwrap();
    assert!(j.diags.is_empty(), "{:?}", j.diags);
    assert_eq!(j.events, w.rt.events);
}
