//! Exact origin lookup for values nested inside selector tables, expanding groups through the
//! same file, include, `selector::GROUP_KEYS`, and reason rules as [`super::fold`].

use super::{EntryPlace, GROUPS, LineStarts, read_files, settings_root, shown_path};
use crate::{ConfigLayout, selector};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// Where a value written inside a selector table (directly or via a group) is defined.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NestedPlace {
    pub path: PathBuf,
    pub column: u32,
    pub place: EntryPlace,
}

type FieldPlaces = HashMap<(String, String), (Vec<NestedPlace>, HashSet<NestedPlace>)>;
type TableIndex = HashMap<(PathBuf, u32, u32), FieldPlaces>;

/// Values inside requested selector tables of a configuration, indexed once per run.
pub struct TablePlaces {
    tables: TableIndex,
    canon_paths: HashMap<PathBuf, PathBuf>,
}

impl TablePlaces {
    /// Index occurrences of `wanted_values` (expanded through groups, keeping each distinct group
    /// definition and innermost reason) inside each table entry starting at one of `wanted`
    /// (`(line, column)`, 1-based) in `main` or its included files.
    pub fn open(
        main: &Path,
        root: &Path,
        wanted: &HashMap<PathBuf, Vec<(u32, u32)>>,
        wanted_values: &HashSet<&str>,
    ) -> Option<Self> {
        let text = crate::settings_files::read(main).ok()?;
        let layout = ConfigLayout::of(main);
        let files = read_files(layout, main, &text, None, root).ok()?;
        let shown: Vec<String> = files.iter().map(|f| shown_path(&f.path, root)).collect();
        let parsed: Vec<_> = (files.iter().enumerate())
            .filter_map(|(i, f)| f.doc().map(|doc| (i, f, doc, LineStarts::of(&f.text))))
            .collect();
        let mut groups = HashMap::new();
        for &(i, file, doc, _) in &parsed {
            if let Some(env_root) = settings_root(doc.as_table(), file.layout)
                && let Some(group_table) = env_root.get(GROUPS).and_then(|g| g.as_table_like())
            {
                for (name, item) in group_table.iter() {
                    if let Some(def) = group_def(i, item) {
                        groups.insert(name.to_owned(), def);
                    }
                }
            }
        }
        let graph = GroupGraph::build(&groups, &parsed, &shown, wanted_values);
        let ctx = ExpandCtx {
            files: &parsed,
            shown: &shown,
            graph: &graph,
            wanted_values,
        };
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let mut canon_wanted: HashMap<PathBuf, HashSet<(u32, u32)>> = HashMap::new();
        for (p, positions) in wanted {
            canon_wanted
                .entry(canon(p))
                .or_default()
                .extend(positions.iter().copied());
        }
        let mut tables = TableIndex::new();
        let mut canon_paths = HashMap::with_capacity(parsed.len());
        for (_, file, doc, starts) in &parsed {
            let key = canon(&file.path);
            let Some(wanted_set) = canon_wanted.get(&key) else {
                continue;
            };
            canon_paths.entry(key).or_insert_with(|| file.path.clone());
            index_tables(
                doc.as_table(),
                &file.path,
                starts,
                &file.text,
                wanted_set,
                &ctx,
                &mut tables,
            );
        }
        Some(Self {
            tables,
            canon_paths,
        })
    }

    /// Every defining place of `value` at dotted `field` inside the table starting at
    /// `(path, line, column)`.
    pub fn resolve(
        &self,
        path: &Path,
        line: u32,
        column: u32,
        field: &str,
        value: &str,
    ) -> &[NestedPlace] {
        self.tables
            .get(&(path.to_path_buf(), line, column))
            .or_else(|| {
                let loaded = self.canon_paths.get(&std::fs::canonicalize(path).ok()?)?;
                self.tables.get(&(loaded.clone(), line, column))
            })
            .and_then(|m| m.get(&(field.to_owned(), value.to_owned())))
            .map_or(&[], |(list, _)| list.as_slice())
    }
}

enum GroupEntries {
    Array(toml_edit::Array),
    Tables(toml_edit::ArrayOfTables),
}

struct GroupDef {
    file_idx: usize,
    reason: Option<String>,
    entries: GroupEntries,
}

fn group_def(file_idx: usize, item: &toml_edit::Item) -> Option<GroupDef> {
    let Some(table) = item.as_table_like() else {
        return Some(GroupDef {
            file_idx,
            reason: None,
            entries: GroupEntries::Array(item.as_array()?.clone()),
        });
    };
    let reason = table
        .get("reason")
        .and_then(|r| r.as_str())
        .map(str::to_owned);
    let entries_item = table.get("entries")?;
    let entries = if let Some(array) = entries_item.as_array() {
        GroupEntries::Array(array.clone())
    } else {
        GroupEntries::Tables(entries_item.as_array_of_tables()?.clone())
    };
    Some(GroupDef {
        file_idx,
        reason,
        entries,
    })
}

struct GroupLeaf {
    field: String,
    text: String,
    path: PathBuf,
    shown: String,
    line: u32,
    column: u32,
    group: String,
}

enum GroupItem {
    Leaf(GroupLeaf),
    Ref { group: String, prefix: String },
}

struct GroupNode {
    reason: Option<String>,
    items: Vec<GroupItem>,
}

/// Structural group graph storing only direct wanted leaves and edges in expansion order, never
/// flattened ancestor leaf vectors. Single-entry reasonless alias chains are path-compressed and
/// groups that cannot reach any wanted leaf (including dead cyclic subgraphs) are pruned once via
/// reverse BFS.
struct GroupGraph {
    nodes: HashMap<String, GroupNode>,
    aliases: HashMap<String, String>,
    live: HashSet<String>,
}

impl GroupGraph {
    fn build(
        groups: &HashMap<String, GroupDef>,
        files: &[(
            usize,
            &super::File,
            &toml_edit::Document<String>,
            LineStarts,
        )],
        shown: &[String],
        wanted_values: &HashSet<&str>,
    ) -> Self {
        let mut nodes = HashMap::with_capacity(groups.len());
        for (name, def) in groups {
            let (_, file, _, starts) = &files[def.file_idx];
            let mut builder = NodeBuilder {
                wanted_values,
                group: name,
                origin: Origin {
                    path: &file.path,
                    shown: &shown[def.file_idx],
                    starts,
                    text: &file.text,
                },
                items: Vec::new(),
            };
            match &def.entries {
                GroupEntries::Array(list) => {
                    for value in list {
                        builder.collect_value(value, "", true);
                    }
                }
                GroupEntries::Tables(tables) => {
                    for table in tables {
                        builder.collect_table(table, "");
                    }
                }
            }
            nodes.insert(
                name.clone(),
                GroupNode {
                    reason: def.reason.clone(),
                    items: builder.items,
                },
            );
        }
        let aliases = compress_aliases(&nodes);
        let mut reverse: HashMap<String, Vec<String>> = HashMap::new();
        for (name, node) in &nodes {
            for item in &node.items {
                if let GroupItem::Ref { group: child, .. } = item {
                    let target = aliases.get(child).unwrap_or(child);
                    if nodes.contains_key(target) {
                        reverse
                            .entry(target.clone())
                            .or_default()
                            .push(name.clone());
                    }
                }
            }
        }
        let mut live = HashSet::new();
        let mut queue = VecDeque::new();
        for (name, node) in &nodes {
            let has_leaf = node.items.iter().any(|it| matches!(it, GroupItem::Leaf(_)));
            if has_leaf && live.insert(name.clone()) {
                queue.push_back(name.clone());
            }
        }
        while let Some(name) = queue.pop_front() {
            if let Some(parents) = reverse.get(&name) {
                for parent in parents {
                    if live.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        Self {
            nodes,
            aliases,
            live,
        }
    }

    fn resolve_alias<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
    }
}

fn compress_aliases(nodes: &HashMap<String, GroupNode>) -> HashMap<String, String> {
    let raw: HashMap<&str, &str> = nodes
        .iter()
        .filter_map(|(name, node)| {
            if node.reason.is_none()
                && let [GroupItem::Ref { group, prefix }] = node.items.as_slice()
                && prefix.is_empty()
            {
                return Some((name.as_str(), group.as_str()));
            }
            None
        })
        .collect();
    let mut out: HashMap<String, String> = HashMap::with_capacity(raw.len());
    for &start in raw.keys() {
        if out.contains_key(start) {
            continue;
        }
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = start;
        let dest = loop {
            if let Some(known) = out.get(cur) {
                break known.clone();
            }
            let Some(&next) = raw.get(cur) else {
                break cur.to_owned();
            };
            if !seen.insert(cur) {
                break cur.to_owned();
            }
            path.push(cur);
            cur = next;
        };
        for node in path {
            out.insert(node.to_owned(), dest.clone());
        }
    }
    out
}

#[derive(Clone, Copy)]
struct Origin<'a> {
    path: &'a Path,
    shown: &'a str,
    starts: &'a LineStarts,
    text: &'a str,
}

struct NodeBuilder<'a> {
    wanted_values: &'a HashSet<&'a str>,
    group: &'a str,
    origin: Origin<'a>,
    items: Vec<GroupItem>,
}

impl NodeBuilder<'_> {
    fn collect_table(&mut self, table: &dyn toml_edit::TableLike, prefix: &str) {
        for (key, item) in table.iter() {
            let field = join_field(prefix, key);
            let allows_groups = selector::GROUP_KEYS.contains(&key);
            if let Some(v) = item.as_value() {
                self.collect_value(v, &field, allows_groups);
            } else if let Some(tables) = item.as_array_of_tables() {
                for t in tables {
                    self.collect_table(t, &field);
                }
            } else if let Some(t) = item.as_table() {
                self.collect_table(t, &field);
            }
        }
    }

    fn collect_value(&mut self, value: &toml_edit::Value, field: &str, allows_groups: bool) {
        if let Some(s) = value.as_str() {
            if allows_groups && let Some(child) = s.strip_prefix('@') {
                self.items.push(GroupItem::Ref {
                    group: child.to_owned(),
                    prefix: field.to_owned(),
                });
                return;
            }
            if self.wanted_values.contains(s)
                && let Some(span) = value.span()
            {
                let (line, column) = self.origin.starts.line_column(self.origin.text, span.start);
                self.items.push(GroupItem::Leaf(GroupLeaf {
                    field: field.to_owned(),
                    text: s.to_owned(),
                    path: self.origin.path.to_path_buf(),
                    shown: self.origin.shown.to_owned(),
                    line,
                    column,
                    group: self.group.to_owned(),
                }));
            }
        } else if let Some(array) = value.as_array() {
            for v in array {
                self.collect_value(v, field, allows_groups);
            }
        } else if let Some(table) = value.as_inline_table() {
            self.collect_table(table, field);
        }
    }
}

struct ExpandCtx<'a> {
    files: &'a [(
        usize,
        &'a super::File,
        &'a toml_edit::Document<String>,
        LineStarts,
    )],
    shown: &'a [String],
    graph: &'a GroupGraph,
    wanted_values: &'a HashSet<&'a str>,
}

struct TableCollector<'a, 'b> {
    ctx: &'a ExpandCtx<'b>,
    origin: Origin<'a>,
    out: &'a mut FieldPlaces,
    visited: HashSet<(&'b str, String, Option<&'b str>)>,
}

impl<'b> TableCollector<'_, 'b> {
    fn record(&mut self, field: &str, text: &str, place: NestedPlace) {
        let entry = self
            .out
            .entry((field.to_owned(), text.to_owned()))
            .or_default();
        if entry.1.insert(place.clone()) {
            entry.0.push(place);
        }
    }

    fn expand_root(&mut self, root: &str, field: &str) {
        let mut active = HashSet::new();
        self.expand_group(root, field, None, &mut active);
    }

    fn expand_group(
        &mut self,
        name: &str,
        prefix: &str,
        outer_reason: Option<&'b str>,
        active: &mut HashSet<&'b str>,
    ) {
        let resolved = self.ctx.graph.resolve_alias(name);
        let Some((key, node)) = self
            .ctx
            .graph
            .nodes
            .get_key_value(resolved)
            .filter(|(k, _)| self.ctx.graph.live.contains(*k))
        else {
            return;
        };
        let key = key.as_str();
        let reason = node.reason.as_deref().or(outer_reason);
        // Guard active recursion by group name alone so prefix-growing cycles stop immediately,
        // and share visited `(node, prefix, reason)` triples across references in one table.
        if !active.insert(key) {
            return;
        }
        if self.visited.insert((key, prefix.to_owned(), reason)) {
            for item in &node.items {
                match item {
                    GroupItem::Leaf(leaf) => {
                        let place = NestedPlace {
                            path: leaf.path.clone(),
                            column: leaf.column,
                            place: EntryPlace {
                                file: leaf.shown.clone(),
                                line: leaf.line,
                                group: Some(leaf.group.clone()),
                                reason: reason.map(str::to_owned),
                            },
                        };
                        self.record(&join_field(prefix, &leaf.field), &leaf.text, place);
                    }
                    GroupItem::Ref {
                        group: child,
                        prefix: sub_prefix,
                    } => {
                        let next_prefix = join_field(prefix, sub_prefix);
                        self.expand_group(child, &next_prefix, reason, active);
                    }
                }
            }
        }
        active.remove(key);
    }

    fn collect_table(&mut self, table: &dyn toml_edit::TableLike, prefix: &str) {
        for (key, item) in table.iter() {
            let field = join_field(prefix, key);
            let allows_groups = selector::GROUP_KEYS.contains(&key);
            if let Some(v) = item.as_value() {
                self.collect_value(v, &field, allows_groups);
            } else if let Some(tables) = item.as_array_of_tables() {
                for t in tables {
                    self.collect_table(t, &field);
                }
            } else if let Some(t) = item.as_table() {
                self.collect_table(t, &field);
            }
        }
    }

    fn collect_value(&mut self, value: &toml_edit::Value, field: &str, allows_groups: bool) {
        if let Some(s) = value.as_str() {
            if allows_groups && let Some(group_name) = s.strip_prefix('@') {
                self.expand_root(group_name, field);
                return;
            }
            if self.ctx.wanted_values.contains(s)
                && let Some(span) = value.span()
            {
                let (line, column) = self.origin.starts.line_column(self.origin.text, span.start);
                let place = NestedPlace {
                    path: self.origin.path.to_path_buf(),
                    column,
                    place: EntryPlace {
                        file: self.origin.shown.to_owned(),
                        line,
                        group: None,
                        reason: None,
                    },
                };
                self.record(field, s, place);
            }
        } else if let Some(array) = value.as_array() {
            for v in array {
                self.collect_value(v, field, allows_groups);
            }
        } else if let Some(table) = value.as_inline_table() {
            self.collect_table(table, field);
        }
    }
}

fn index_tables(
    table: &dyn toml_edit::TableLike,
    path: &Path,
    starts: &LineStarts,
    text: &str,
    wanted: &HashSet<(u32, u32)>,
    ctx: &ExpandCtx<'_>,
    out: &mut TableIndex,
) {
    for (_, item) in table.iter() {
        if let Some(v) = item.as_value() {
            index_value_tables(v, path, starts, text, wanted, ctx, out);
        } else if let Some(tables) = item.as_array_of_tables() {
            for t in tables {
                record_table(t, t.span(), path, starts, text, wanted, ctx, out);
                index_tables(t, path, starts, text, wanted, ctx, out);
            }
        } else if let Some(t) = item.as_table() {
            index_tables(t, path, starts, text, wanted, ctx, out);
        }
    }
}

fn index_value_tables(
    value: &toml_edit::Value,
    path: &Path,
    starts: &LineStarts,
    text: &str,
    wanted: &HashSet<(u32, u32)>,
    ctx: &ExpandCtx<'_>,
    out: &mut TableIndex,
) {
    if let Some(array) = value.as_array() {
        for v in array {
            index_value_tables(v, path, starts, text, wanted, ctx, out);
        }
    } else if let Some(table) = value.as_inline_table() {
        record_table(table, table.span(), path, starts, text, wanted, ctx, out);
        index_tables(table, path, starts, text, wanted, ctx, out);
    } else if value.as_str().is_some_and(|name| name.starts_with('@')) {
        // An `@name` entry of `layers` or `independent` is the table of one layer.
        let modules = toml_edit::Array::from_iter([value.clone()]);
        let layer = toml_edit::InlineTable::from_iter([("modules", modules)]);
        record_table(&layer, value.span(), path, starts, text, wanted, ctx, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn record_table(
    table: &dyn toml_edit::TableLike,
    span: Option<std::ops::Range<usize>>,
    path: &Path,
    starts: &LineStarts,
    text: &str,
    wanted: &HashSet<(u32, u32)>,
    ctx: &ExpandCtx<'_>,
    out: &mut TableIndex,
) {
    let Some(span) = span else { return };
    let at = starts.line_column(text, span.start);
    if !wanted.contains(&at) {
        return;
    }
    let shown = ctx
        .files
        .iter()
        .find(|(_, f, _, _)| f.path == path)
        .map(|(i, _, _, _)| ctx.shown[*i].as_str())
        .unwrap_or_default();
    let origin = Origin {
        path,
        shown,
        starts,
        text,
    };
    let mut values = FieldPlaces::new();
    let mut collector = TableCollector {
        ctx,
        origin,
        out: &mut values,
        visited: HashSet::new(),
    };
    collector.collect_table(table, "");
    out.insert((path.to_path_buf(), at.0, at.1), values);
}

fn join_field(prefix: &str, key: &str) -> String {
    match (prefix.is_empty(), key.is_empty()) {
        (true, _) => key.to_owned(),
        (false, true) => prefix.to_owned(),
        (false, false) => format!("{prefix}.{key}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_nested_groups_reasons_tables_and_respects_group_keys() {
        let dir = std::env::temp_dir().join(format!("heki_table_places_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join("heki.toml");
        std::fs::write(
            &cfg,
            "[groups]
a = { reason = \"from-a\", entries = [\"pkg.x:Store\"] }
b = [\"pkg.x:Store\"]
outer = { reason = \"from-outer\", entries = [\"@b\"] }
unused = [\"pkg.x:Store\"]

[[groups.tbl.entries]]
classes = \"pkg.x:Store\"
attributes = \"*\"
sub.flag = \"x\"

[[groups.tbl.entries.exclude]]
classes = \"pkg.y:Other\"

[[write-owners]]
name = \"w\"
allowed-writers = [\"app\"]

[[write-owners.targets]]
classes = \"@unused\"
attributes = \"*\"
exclude = [\"@a\", \"@outer\", \"@tbl\"]
",
        )
        .unwrap();
        let mut wanted = HashMap::new();
        wanted.insert(cfg.clone(), vec![(19, 1)]);
        let wanted_values: HashSet<&str> = ["pkg.x:Store"].into_iter().collect();
        let places = TablePlaces::open(&cfg, &dir, &wanted, &wanted_values).unwrap();
        let excl = places.resolve(&cfg, 19, 1, "exclude", "pkg.x:Store");
        assert_eq!(excl.len(), 2);
        assert_eq!(
            (
                excl[0].place.line,
                excl[0].place.group.as_deref(),
                excl[0].place.reason.as_deref()
            ),
            (2, Some("a"), Some("from-a"))
        );
        assert_eq!(
            (
                excl[1].place.line,
                excl[1].place.group.as_deref(),
                excl[1].place.reason.as_deref()
            ),
            (3, Some("b"), Some("from-outer"))
        );
        let tbl = places.resolve(&cfg, 19, 1, "exclude.classes", "pkg.x:Store");
        assert_eq!(tbl.len(), 1);
        assert_eq!(
            (tbl[0].place.line, tbl[0].place.group.as_deref()),
            (8, Some("tbl"))
        );
        assert!(
            places
                .resolve(&cfg, 19, 1, "classes", "pkg.x:Store")
                .is_empty()
        );
        #[cfg(unix)]
        {
            let link = dir.join("link.toml");
            let link2 = dir.join("link2.toml");
            let _ = std::fs::remove_file(&link);
            let _ = std::fs::remove_file(&link2);
            std::os::unix::fs::symlink("heki.toml", &link).unwrap();
            std::os::unix::fs::symlink("heki.toml", &link2).unwrap();
            let linked = places.resolve(&link, 19, 1, "exclude", "pkg.x:Store");
            assert_eq!(linked.len(), 2);
            let mut merged = HashMap::new();
            merged.insert(link.clone(), vec![(19, 1)]);
            merged.insert(link2.clone(), vec![(2, 5)]);
            let via_canon = TablePlaces::open(&cfg, &dir, &merged, &wanted_values).unwrap();
            assert_eq!(
                via_canon
                    .resolve(&link, 19, 1, "exclude", "pkg.x:Store")
                    .len(),
                2
            );
            assert_eq!(
                via_canon
                    .resolve(&cfg, 19, 1, "exclude", "pkg.x:Store")
                    .len(),
                2
            );
            assert_eq!(
                via_canon
                    .resolve(&link2, 2, 5, "entries", "pkg.x:Store")
                    .len(),
                1
            );
        }
        let order_cfg = dir.join("order.toml");
        std::fs::write(
            &order_cfg,
            "[groups]
leaf = [\"shop.core\"]
skip = [\"@leaf\", \"shop.core\"]

[[effect-boundaries]]
scopes = [{ modules = [\"shop.*\"], exclude = [\"@skip\"] }]
",
        )
        .unwrap();
        let mut order_wanted = HashMap::new();
        order_wanted.insert(order_cfg.clone(), vec![(6, 11)]);
        let order_values: HashSet<&str> = ["shop.core"].into_iter().collect();
        let order_places =
            TablePlaces::open(&order_cfg, &dir, &order_wanted, &order_values).unwrap();
        let ordered = order_places.resolve(&order_cfg, 6, 11, "exclude", "shop.core");
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0].place.line, 2);
        assert_eq!(ordered[1].place.line, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounds_cycles_diamond_ancestors_alias_chains_and_distinct_leaf_chains() {
        let dir =
            std::env::temp_dir().join(format!("heki_table_places_bounds_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join("heki.toml");
        let mut text = String::from("[groups]\n");
        text.push_str("cyc = [{ exclude = [\"@cyc\"] }]\n");
        text.push_str("live_cyc = [\"pkg.x:S0\", { exclude = [\"@live_cyc\"] }]\n");
        text.push_str("d0 = [\"@d0\"]\n");
        for i in 1..=80 {
            text.push_str(&format!("d{i} = [\"@d{}\", \"@d{}\"]\n", i - 1, i - 1));
        }
        text.push_str("leaf = [\"pkg.other:Item\"]\n");
        text.push_str("alias0 = [\"@leaf\"]\n");
        for i in 1..4000 {
            text.push_str(&format!("alias{i} = [\"@alias{}\"]\n", i - 1));
        }
        text.push_str("c0 = [\"pkg.x:S0\"]\n");
        for i in 1..200 {
            text.push_str(&format!("c{i} = [\"@c{}\", \"pkg.x:S{i}\"]\n", i - 1));
        }
        text.push_str("s0 = { reason = \"s0\", entries = [\"pkg.x:Shared\"] }\n");
        for i in 1..800 {
            text.push_str(&format!(
                "s{i} = {{ reason = \"s{i}\", entries = [\"@s{}\"] }}\n",
                i - 1
            ));
        }
        let mut excl = vec![
            "\"@cyc\"".to_owned(),
            "\"@live_cyc\"".to_owned(),
            "\"@d80\"".to_owned(),
            "\"@c199\"".to_owned(),
        ];
        for i in 0..800 {
            excl.push(format!("\"@s{i}\""));
        }
        for i in 0..200 {
            text.push_str(&format!(
                "r{i} = {{ reason = \"r{i}\", entries = [\"@alias3999\"] }}\n"
            ));
            excl.push(format!("\"@r{i}\""));
        }
        let table_line = text.lines().count() + 2;
        text.push_str(&format!(
            "\n[[write-owners]]\nname = \"w\"\nallowed-writers = [\"app\"]\ntargets = [{{ classes = \"pkg.x:Store\", attributes = \"*\", exclude = [{}] }}]\n",
            excl.join(", ")
        ));
        std::fs::write(&cfg, &text).unwrap();
        let target_line = u32::try_from(table_line + 3).unwrap();
        let mut wanted = HashMap::new();
        wanted.insert(cfg.clone(), vec![(target_line, 12)]);
        let mut owned: Vec<String> = (0..200).map(|i| format!("pkg.x:S{i}")).collect();
        owned.push("pkg.x:Shared".to_owned());
        let wanted_values: HashSet<&str> = owned.iter().map(String::as_str).collect();
        let places = TablePlaces::open(&cfg, &dir, &wanted, &wanted_values).unwrap();
        assert!(
            places
                .resolve(&cfg, target_line, 12, "exclude", "pkg.other:Item")
                .is_empty()
        );
        assert_eq!(
            places
                .resolve(&cfg, target_line, 12, "exclude", "pkg.x:S0")
                .len(),
            2
        );
        assert_eq!(
            places
                .resolve(&cfg, target_line, 12, "exclude", "pkg.x:S199")
                .len(),
            1
        );
        assert_eq!(
            places
                .resolve(&cfg, target_line, 12, "exclude", "pkg.x:Shared")
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
