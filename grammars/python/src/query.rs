use lignin_ql::resource::{Event, Statement, returned_names, stored_name};

pub(super) fn resources<'a>(stmt: Statement, tokens: &[&'a str], emit: &mut dyn FnMut(Event<'a>)) {
    match stmt {
        Statement::Branch => return,
        Statement::Scoped => {
            for w in tokens.windows(2) {
                if matches!(w[0], "with" | ",") {
                    emit(Event::Close(w[1]));
                }
            }
            return;
        }
        Statement::Return => returned_names(tokens, &["return", ",", "("], &[".", "(", "["], emit),
        Statement::Other => {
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
                if let Some(&name) = lhs.first()
                    && !lhs.contains(&".")
                    && rhs.starts_with(&["open", "("])
                {
                    emit(Event::Acquire { name, error: None });
                }
            }
        }
    }
    for w in tokens.windows(4) {
        if w[1..] == [".", "close", "("] {
            emit(Event::Close(w[0]));
        }
    }
}
