//! Collect facts from the completed event stream before the tree sink follows Pratt links.
//! Only the grammar's selected fields in this body can affect its interface or dependencies.

use lignin_base::BoundaryRule;

use crate::{EventTag, FlatEvent, RawImportSpec, cover};

fn field(events: &[FlatEvent], slot: u16) -> Option<(usize, &[FlatEvent])> {
    let start = cover::children(events).nth(slot as usize)?;
    let end = if events[start].tag() == EventTag::Start {
        cover::end(events, start)
    } else {
        start + 1
    };
    Some((start, &events[start..end]))
}

fn tokens<'a>(source: &'a str, events: &'a [FlatEvent]) -> impl Iterator<Item = &'a str> {
    let mut nested = 0u32;
    events.iter().filter_map(move |event| {
        match event.tag() {
            EventTag::BoundaryEnter => nested += 1,
            EventTag::BoundaryExit => nested = nested.saturating_sub(1),
            EventTag::Token if nested == 0 && event.payload_b != 0 => {
                let start = event.payload_a as usize;
                return source.get(start..start.checked_add(event.payload_b as usize)?);
            }
            _ => {}
        }
        None
    })
}

pub fn scan_boundary_meta<S: AsRef<str>>(
    source: &str,
    events: &[FlatEvent],
    rules: &[BoundaryRule<S>],
) -> (bool, Box<[RawImportSpec]>) {
    if rules.is_empty() {
        return (false, Box::new([]));
    }
    let mut member_write = false;
    let mut imports = Vec::new();
    let mut nested = 0u32;
    for (i, event) in events.iter().enumerate() {
        match event.tag() {
            EventTag::BoundaryEnter => nested += 1,
            EventTag::BoundaryExit => nested = nested.saturating_sub(1),
            EventTag::Start if nested == 0 && !event.is_list() => {
                let node = &events[i..];
                for rule in rules {
                    match rule {
                        BoundaryRule::MemberWrite {
                            kind,
                            slot,
                            receiver,
                            separator,
                        } if !member_write && event.kind() == u32::from(*kind) => {
                            if let Some((_, lhs)) = field(node, *slot) {
                                let mut target = tokens(source, lhs);
                                member_write = target.next() == Some(receiver.as_ref())
                                    && target.next().is_some_and(|s| s.parse() == Ok(*separator))
                                    && target.next().is_some()
                                    && target.next().is_none();
                            }
                        }
                        BoundaryRule::LocalImport {
                            kind,
                            slot,
                            relative,
                        } if event.kind() == u32::from(*kind) => {
                            let Some((start, path)) = field(node, *slot) else {
                                continue;
                            };
                            let level = relative.map_or(0, |marker| {
                                tokens(source, &node[..start])
                                    .flat_map(str::chars)
                                    .filter(|&c| c == marker)
                                    .count()
                            });
                            let specifier: String = tokens(source, path).collect();
                            if !specifier.is_empty() || level != 0 {
                                imports.push(RawImportSpec {
                                    specifier: specifier.into_boxed_str(),
                                    relative_level: level.min(u8::MAX as usize) as u8,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    (member_write, imports.into_boxed_slice())
}
