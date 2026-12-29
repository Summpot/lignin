use lignin_ql::resource::{Event, Statement, returned_names, stored_name};

pub(super) fn resources<'a>(stmt: Statement, tokens: &[&'a str], emit: &mut dyn FnMut(Event<'a>)) {
    match stmt {
        Statement::Branch => {
            for w in tokens.windows(3) {
                if w[2] == "nil" && matches!(w[1], "!=" | "==") {
                    emit(Event::Failed {
                        error: w[0],
                        on_true: w[1] == "!=",
                    });
                }
            }
            return;
        }
        Statement::Return => returned_names(tokens, &["return", ",", "("], &[".", "(", "["], emit),
        _ => {
            if let Some(i) = tokens.iter().position(|t| matches!(*t, ":=" | "=")) {
                let lhs = &tokens[..i];
                let rhs = &tokens[i + 1..];
                let rhs = rhs.strip_suffix(&[";"]).unwrap_or(rhs);
                if tokens[i] == "="
                    && let Some(name) = stored_name(lhs, rhs, ".")
                {
                    emit(Event::Escape(name));
                    return;
                }
                let lhs = lhs.strip_prefix(&["var"]).unwrap_or(lhs);
                if let Some(&name) = lhs.first()
                    && name != "_"
                    && !lhs.contains(&".")
                    && matches!(
                        rhs,
                        [
                            "os",
                            ".",
                            "Open" | "OpenFile" | "Create" | "CreateTemp",
                            "(",
                            ..
                        ]
                    )
                {
                    let error = match lhs {
                        [_, ",", err, ..] if *err != "_" => Some(*err),
                        _ => None,
                    };
                    emit(Event::Acquire { name, error });
                }
            }
        }
    }
    for w in tokens.windows(4) {
        if w[1..] == [".", "Close", "("] {
            emit(Event::Close(w[0]));
        }
    }
}
