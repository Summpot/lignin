#![cfg(feature = "sem")]
use lignin_lang_tsx::{TsxDeclaration as Declaration, executable_bodies, parse_tsx as parse};
#[path = "../../javascript/tests/shared/flow.rs"]
mod common;
#[path = "../../typescript/tests/shared/typed.rs"]
mod typed;

#[test]
fn jsx_children_attributes_and_event_handlers() {
    use lignin_sem::flow::Nullness::*;
    let list = common::bodies(
        "function view(x) { return <Panel a={first()} b={x.attr()} onClick={()=>x.event()}><span>{x?.child()}</span>{last()}</Panel>; }",
    );
    assert_eq!(list.len(), 2);
    assert_eq!(
        common::calls(&list[0]),
        ["first", "attr", "child", "last", "Panel"]
    );
    assert_eq!(common::receiver(&list[0], "attr"), Maybe);
    assert_eq!(common::receiver(&list[0], "child"), NonNull);
    assert_eq!(common::receiver(&list[1], "event"), Maybe);
    assert!(list[1].bindings.context.captures.contains_key("x"));
}
