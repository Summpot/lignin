//! Process-isolated scans of the versioned mixed-language benchmark workspace.
use crate::{ExpectIo, read_source};
use lignin_base::{LanguageId, TextRange, TextSize};
use lignin_db::{DatalogSession, DiskCache, RootKind, TargetProfile, Vfs};
use std::{io::Write, path::Path, time::Instant};

pub fn scan(dir: &Path, mode: &str, edits: usize) {
    let source = match mode {
        "light" => include_str!("../benchmarks/light.ligq"),
        "heavy" => include_str!("../benchmarks/heavy.ligq"),
        _ => panic!("unknown workload"),
    };
    let start = Instant::now();
    let mut ws = lignin_ffi::builtin_workspace();
    let paths = Vfs::discover_paths(dir, &[])
        .expect_io(dir.display())
        .into_iter()
        .filter_map(|path| {
            let lang = match path.extension()?.to_str()? {
                "py" => LanguageId(1),
                "go" => LanguageId(2),
                _ => return None,
            };
            Some((path, lang))
        })
        .collect::<Vec<_>>();
    let cache = dir.parent().unwrap().join(format!("{mode}.redb"));
    ws.attach_disk_cache(DiskCache::open_shared(&cache).expect_io(cache.display()));
    let ids = ws
        .add_disk_files(&paths, RootKind::Workspace)
        .expect_io(dir.display());
    let workspace_parses = ws.parse_count();
    ws.discover_project(dir, &[], &TargetProfile::default())
        .expect_io(dir.display());
    let before_query = ws.parse_count();
    let interface_parses = before_query - workspace_parses;
    eprintln!(
        "Loaded {} files, {workspace_parses} workspace parses and {interface_parses} interface parses in {:.3}s",
        ids.len(),
        start.elapsed().as_secs_f64()
    );
    let prog = lignin_ql::parse_ligq(source).unwrap();
    let mut session = DatalogSession::run_program(&ws.snapshot(), &prog).unwrap();
    let hits = prog
        .queries
        .iter()
        .map(|q| session.engine.relation_len(&q.rule.head.predicate))
        .collect::<Vec<_>>();
    let after = ws.parse_count();
    let elapsed = start.elapsed().as_secs_f64();
    eprintln!(
        "Query counts {hits:?}, engine diagnostics {:?}",
        session.engine.diagnostics
    );
    assert!(
        session.engine.diagnostics.is_empty(),
        "incomplete query result"
    );
    assert!(hits.iter().any(|&v| v > 0));
    ws.evict_workspace_to_warm();
    if edits > 0 {
        assert_eq!(mode, "heavy");
        assert_eq!(edits % 2, 0);
        let (i, (path, _)) = paths
            .iter()
            .enumerate()
            .find(|(_, (p, _))| p.ends_with("github.com/gin-gonic/gin/auth.go"))
            .expect("edit benchmark requires Gin auth.go");
        let text = read_source(path);
        let names = lignin_ql::active_predicate_names(&prog);
        let active = lignin_ql::CanonicalPredicateSet(names.keys().copied().collect());
        let target = "BasicAuthForRealm";
        for (label, prefix, replacement) in [
            ("local", "return ", "BasicAuthForProxy"),
            ("interface", "func ", "BasicAuthForOther"),
        ] {
            let at = text.find(&format!("{prefix}{target}(")).unwrap() + prefix.len();
            assert_eq!(target.len(), replacement.len());
            let range = TextRange::new(TextSize(at as u32), TextSize((at + target.len()) as u32));
            let mut timings = Vec::new();
            for turn in 0..edits + 2 {
                let t = Instant::now();
                ws.edit_file(
                    ids[i],
                    range,
                    if turn % 2 == 0 { replacement } else { target },
                );
                session
                    .sync_from_snapshot(&ws.snapshot(), &names, &active)
                    .unwrap();
                let ms = t.elapsed().as_secs_f64() * 1000.;
                if turn >= 2 {
                    timings.push(ms);
                }
                assert!(session.engine.diagnostics.is_empty());
                assert_eq!(session.last_revision, ws.revision());
                if turn % 2 == 1 {
                    for (query, expected) in prog.queries.iter().zip(&hits) {
                        assert_eq!(
                            session.engine.relation_len(&query.rule.head.predicate),
                            *expected
                        );
                    }
                }
            }
            timings.sort_by(f64::total_cmp);
            eprintln!(
                "heavy {label}: {edits} edits, P50 {:.3}ms, P99 {:.3}ms",
                timings[(edits - 1) / 2],
                timings[(edits * 99).div_ceil(100) - 1]
            );
        }
        return;
    }
    println!(
        "{} {workspace_parses} {interface_parses} {after} {elapsed:.3} {hits:?}",
        ids.len()
    );
    std::io::stdout()
        .flush()
        .expect_io("could not write audit results");
    let _ = std::io::stdin().read_line(&mut String::new());
    std::hint::black_box((&ws, &session));
}

/// Emit reference-to-declaration edges by source position or builtin identity. The codemod
/// only inserts parentheses, so ignore those bytes when computing columns.
pub fn bindings(path: &Path) {
    use lignin_ql::FactValue;
    let source = read_source(path);
    let mut ws = lignin_ffi::builtin_workspace();
    let file = ws.add_file(
        lignin_db::VfsPath::new("base64.py"),
        RootKind::Workspace,
        LanguageId(1),
        &source,
    );
    let snapshot = ws.snapshot();
    let query = lignin_ql::parse_ligq(
        r#"(query (resolves_to ?r ?d) (emit-diagnostic :kind "binding" :node ?r))"#,
    )
    .unwrap();
    let session = DatalogSession::run_program(&snapshot, &query).expect("binding projection");
    let mut ids = Vec::new();
    for row in session.engine.relation("resolves_to") {
        let [FactValue::Ast(src), FactValue::Ast(dst)] = row.0.as_slice() else {
            panic!("invalid binding row")
        };
        let canonical = |id| session.bridge.interns.resolve_canonical(id).unwrap();
        let reference = canonical(*src);
        if reference.file == file {
            ids.push((reference, canonical(*dst)));
        }
    }
    assert!(
        ids.iter().any(|(_, d)| d.file == file),
        "base64 must have local bindings"
    );
    let builtin = |id: lignin_base::CanonicalAstId| {
        matches!(
            id.file,
            lignin_sem::scope::PYTHON_BUILTINS_FILE | lignin_sem::scope::GO_UNIVERSE_FILE
        )
    };
    let concrete = ids
        .iter()
        .flat_map(|&(r, d)| [r, d])
        .filter(|&id| !builtin(id))
        .collect::<Vec<_>>();
    let spans = snapshot.resolve_spans(&concrete);
    assert_eq!(spans.len(), concrete.len());
    let lines = source.lines().collect::<Vec<_>>();
    let mut spans = spans.into_iter();
    let mut position = |id: lignin_base::CanonicalAstId| {
        if builtin(id) {
            return format!("builtin/{}/{}", id.file.0, id.local.0);
        }
        let span = spans.next().unwrap();
        assert_eq!(id.file, span.file);
        let pos = span.line_col;
        let mut col = pos.col as usize;
        if id.file == file {
            let line = lines[pos.line as usize].as_bytes();
            col = line[..col]
                .iter()
                .filter(|&&b| !matches!(b, b'(' | b')'))
                .count();
        }
        format!("{} {} {col}", span.path.0, pos.line)
    };
    let mut rows = ids
        .into_iter()
        .map(|(r, d)| (position(r), position(d)))
        .collect::<Vec<_>>();
    rows.sort_unstable();
    for (src, dst) in rows {
        println!("{src} -> {dst}");
    }
}
