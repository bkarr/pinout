//! Overlays (spec §9 step 6, C-7f): a second TOML file merged into the
//! config's tree before it is read, so that the result is the config as if
//! the overlay had been edited into it. Every value taken from the overlay
//! keeps its place in the overlay file, so errors in it are reported there.

use std::sync::Arc;

use crate::diag::{FileId, Origin};
use crate::raw::{Cx, Entry, Node, NodeKind};

/// Merges `overlay` into `config`, the root tables of the two files.
/// What an overlay may not contain is reported as `overlay::table` and
/// left out. Returns the groups the overlay names, in its order.
pub(super) fn merge(cx: &Cx<'_>, config: &mut Node, mut overlay: Node) -> Vec<String> {
    stamp(&mut overlay, cx.file);
    let mut groups = Vec::new();
    let NodeKind::Table(entries) = overlay.kind else {
        return groups;
    };
    for e in entries {
        match e.key.as_str() {
            // Read, and checked, as the config's own would be.
            "format" => put(config, e),
            "process" => {
                if let Some(entries) = table_of(cx, e, "process") {
                    for g in entries {
                        if let Some(name) = merge_group(cx, config, g) {
                            groups.push(name);
                        }
                    }
                }
            }
            "vars" => {
                if let Some(entries) = table_of(cx, e, "vars") {
                    if let Some(vars) = child_table(config, "vars", overlay.span, cx.file) {
                        for v in entries {
                            put(vars, v);
                        }
                    }
                }
            }
            "objects" => {
                if let Some(entries) = table_of(cx, e, "objects") {
                    let Some(objects) = child_table(config, "objects", overlay.span, cx.file)
                    else {
                        continue;
                    };
                    for o in entries {
                        if find(objects, &o.key).is_some() {
                            refuse(
                                cx,
                                &o,
                                &format!("objects.{}", o.key),
                                format!(
                                    "object `{}` is in the config; an overlay can add objects, not change them",
                                    o.key
                                ),
                            );
                        } else {
                            push(objects, o);
                        }
                    }
                }
            }
            other => {
                let what = match other {
                    "app" => "`[app]`".to_owned(),
                    "stage" => "stages".to_owned(),
                    "fanout" => "fan-outs".to_owned(),
                    "job" => "jobs".to_owned(),
                    "watch" => "watches".to_owned(),
                    _ => format!("`{other}`"),
                };
                refuse(
                    cx,
                    &e,
                    other,
                    format!(
                        "an overlay cannot change {what}; it may have `[process.<name>]`, `[vars]`, new `[objects]` and `format`"
                    ),
                );
            }
        }
    }
    groups
}

/// One `[process.<name>]` of the overlay: merged into the config's group of
/// that name, or added as a new tool group. The name, if it was taken.
fn merge_group(cx: &Cx<'_>, config: &mut Node, mut g: Entry) -> Option<String> {
    let path = format!("process.{}", g.key);
    let NodeKind::Table(entries) = &mut g.node.kind else {
        refuse(
            cx,
            &g,
            &path,
            format!(
                "expected a table for group `{}`, found {}",
                g.key,
                g.node.type_name()
            ),
        );
        return None;
    };
    let process = child_table(config, "process", g.key_span, cx.file)?;
    let name = g.key.clone();
    if let Some(existing) = find(process, &name) {
        if let Some(tool) = entries.iter().position(|e| e.key == "tool") {
            let tool = entries.remove(tool);
            refuse(
                cx,
                &tool,
                &format!("{path}.tool"),
                format!(
                    "an overlay cannot change `tool` of group `{name}`: that would change the stages"
                ),
            );
        }
        merge_into(existing, g.node, false);
        return Some(name);
    }
    let tool = entries
        .iter()
        .any(|e| e.key == "tool" && e.node.kind == NodeKind::Bool(true));
    if !tool {
        refuse(
            cx,
            &g,
            &path,
            format!(
                "`{name}` is not a group of the config; an overlay can add only a tool group (`tool = true`)"
            ),
        );
        return None;
    }
    push(process, g);
    Some(name)
}

/// Merges the table `from` into `into`, key by key: a table into a table,
/// and anything else in place of what was there. The entries of a `vars`
/// table are variable definitions, each replaced whole (`shallow`).
fn merge_into(into: &mut Node, from: Node, shallow: bool) {
    if !matches!(into.kind, NodeKind::Table(_)) {
        *into = from;
        return;
    }
    let NodeKind::Table(entries) = from.kind else {
        *into = from;
        return;
    };
    for e in entries {
        let deep = !shallow && matches!(e.node.kind, NodeKind::Table(_));
        match find(into, &e.key) {
            Some(existing) if deep && matches!(existing.kind, NodeKind::Table(_)) => {
                let shallow = e.key == "vars";
                merge_into(existing, e.node, shallow);
            }
            _ => put(into, e),
        }
    }
}

/// The entries of an overlay table, or `overlay::table` if it is not one.
fn table_of(cx: &Cx<'_>, e: Entry, path: &str) -> Option<Vec<Entry>> {
    match e.node.kind {
        NodeKind::Table(entries) => Some(entries),
        _ => {
            refuse(
                cx,
                &e,
                path,
                format!(
                    "expected a table for `{path}`, found {}",
                    e.node.type_name()
                ),
            );
            None
        }
    }
}

fn refuse(cx: &Cx<'_>, e: &Entry, path: &str, message: String) {
    let at = Origin {
        file: e.node.file.unwrap_or(cx.file),
        span: Some(e.key_span),
        path: Arc::from(path),
    };
    cx.report("overlay::table", &at, message);
}

/// Marks every value of the overlay as being in its file.
fn stamp(node: &mut Node, file: FileId) {
    node.file = Some(file);
    match &mut node.kind {
        NodeKind::Array(items) => items.iter_mut().for_each(|n| stamp(n, file)),
        NodeKind::Table(entries) => entries.iter_mut().for_each(|e| stamp(&mut e.node, file)),
        _ => {}
    }
}

fn find<'n>(table: &'n mut Node, key: &str) -> Option<&'n mut Node> {
    match &mut table.kind {
        NodeKind::Table(entries) => entries
            .iter_mut()
            .find(|e| e.key == key)
            .map(|e| &mut e.node),
        _ => None,
    }
}

/// Replaces the entry of the same key, in its place, or adds it.
fn put(table: &mut Node, e: Entry) {
    if let NodeKind::Table(entries) = &mut table.kind {
        match entries.iter_mut().find(|x| x.key == e.key) {
            Some(x) => *x = e,
            None => entries.push(e),
        }
    }
}

fn push(table: &mut Node, e: Entry) {
    if let NodeKind::Table(entries) = &mut table.kind {
        entries.push(e);
    }
}

/// The config's table under `key`, made (empty, at the overlay's place)
/// if the config has none. `None` if the config's `key` is not a table:
/// it keeps its own error, and nothing is merged into it.
fn child_table<'n>(
    root: &'n mut Node,
    key: &str,
    span: crate::diag::Span,
    file: FileId,
) -> Option<&'n mut Node> {
    let NodeKind::Table(entries) = &mut root.kind else {
        return None;
    };
    if !entries.iter().any(|e| e.key == key) {
        entries.push(Entry {
            key: key.to_owned(),
            key_span: span,
            node: Node {
                span,
                file: Some(file),
                kind: NodeKind::Table(Vec::new()),
            },
        });
    }
    entries
        .iter_mut()
        .find(|e| e.key == key)
        .map(|e| &mut e.node)
        .filter(|n| matches!(n.kind, NodeKind::Table(_)))
}
