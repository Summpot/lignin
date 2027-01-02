#![cfg(feature = "sem")]
use lignin_lang_typescript::{
    TypescriptDeclaration as Declaration, executable_bodies, parse_typescript as parse,
};
#[path = "../../javascript/tests/shared/flow.rs"]
mod common;
#[path = "shared/typed.rs"]
mod typed;

#[test]
fn angle_assertions_preserve_runtime_nulls() {
    let b = common::body("let y = <Foo>null; y.use();");
    assert_eq!(
        common::receiver(&b, "use"),
        lignin_sem::flow::Nullness::Null
    );
}
