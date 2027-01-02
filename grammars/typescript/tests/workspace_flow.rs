#![cfg(feature = "workspace")]
use lignin_lang_typescript::{TypescriptLanguage as Language, executable_bodies};
#[path = "../../javascript/tests/shared/workspace.rs"]
mod common;

#[test]
fn imported_types_and_nullable_parameters_are_bound_in_their_own_module() {
    use common::{analyze, files, receiver};
    use lignin_sem::flow::Nullness::*;
    let (ws, ids) = files(&[
        (
            "model",
            "export class A { ready():string {return 'ok'} } export function make(): A {return new A()}",
        ),
        (
            "caller",
            "import { A as Model, make } from './model'; function run(x?:Model){ if(x !== undefined) x.ready().one(); make().ready().two(); }",
        ),
    ]);
    let b = analyze(&ws.snapshot(), ids[1], 0);
    for method in ["ready", "one", "two"] {
        assert_eq!(receiver(&b, method), NonNull, "{method}");
    }
}
