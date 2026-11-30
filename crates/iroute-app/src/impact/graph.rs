use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{execution::RunError, execution_files::relative_path};

use super::{
    Direction, Evidence, File, ImpactEdge, ImpactNode, ImpactReport, MAX_RESULT_EDGES,
    UnknownDependency, module_path,
    syntax::{Language, Relation, SourceRange, Target},
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct NodeId {
    pub file: usize,
    pub symbol: Option<usize>,
}

impl NodeId {
    fn file(file: usize) -> Self {
        Self { file, symbol: None }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Edge {
    from: NodeId,
    to: NodeId,
    relation: Relation,
    at: SourceRange,
    provenance: &'static str,
    confidence: &'static str,
}

type Bindings<'a> = BTreeMap<(usize, &'a str), Option<NodeId>>;

pub(super) struct Graph<'a> {
    pub files: &'a [File],
    paths: BTreeMap<&'a str, usize>,
    declarations: Bindings<'a>,
    edges: BTreeSet<Edge>,
    unknown: BTreeMap<NodeId, Vec<UnknownDependency>>,
}

impl<'a> Graph<'a> {
    pub(super) fn source_lines(&self, node: NodeId) -> (usize, usize) {
        let parsed = &self.files[node.file].parsed;
        node.symbol.map_or((1, parsed.line_count), |symbol| {
            let range = parsed.declarations[symbol].extent;
            (range.start_line, range.end_line)
        })
    }

    pub fn build(
        files: &'a [File],
        manifests: &[String],
        deadline: Instant,
    ) -> Result<Self, RunError> {
        let paths = files
            .iter()
            .enumerate()
            .map(|(i, file)| (file.path.as_str(), i))
            .collect();
        let mut graph = Self {
            files,
            paths,
            declarations: BTreeMap::new(),
            edges: BTreeSet::new(),
            unknown: BTreeMap::new(),
        };
        for (file, entry) in files.iter().enumerate() {
            for (symbol, decl) in entry.parsed.declarations.iter().enumerate() {
                let id = NodeId {
                    file,
                    symbol: Some(symbol),
                };
                remember(&mut graph.declarations, file, &decl.name, id);
                if decl.default_export {
                    remember(&mut graph.declarations, file, "default", id);
                }
            }
        }
        let rust_roots: Vec<_> = files
            .iter()
            .map(|file| rust_root(Path::new(&file.path), manifests))
            .collect();
        let mut bindings = BTreeMap::new();
        for (file, entry) in files.iter().enumerate() {
            for fact in &entry.parsed.facts {
                if let Target::Import {
                    path,
                    member,
                    binding: Some(alias),
                } = &fact.target
                {
                    if let Some(target) =
                        graph.resolve_import(file, &rust_roots[file], path, member.as_deref())
                    {
                        remember(&mut bindings, file, alias, target);
                    } else {
                        bindings.insert((file, alias.as_str()), None);
                    }
                }
            }
        }
        let mut count = 0;
        for (file, entry) in files.iter().enumerate() {
            for fact in &entry.parsed.facts {
                count += 1;
                if count > 65_536 || Instant::now() >= deadline {
                    return Err(RunError::budget(
                        "The dependency graph exceeds its limits. Select a narrower project folder.",
                    ));
                }
                let from = NodeId {
                    file,
                    symbol: fact.owner,
                };
                let to = match &fact.target {
                    Target::Unknown(reason) => {
                        graph.add_unknown(from, fact.relation, fact.at, reason);
                        continue;
                    }
                    Target::Import { path, member, .. } => {
                        graph.resolve_import(file, &rust_roots[file], path, member.as_deref())
                    }
                    Target::Name(name) => {
                        graph.resolve_name(file, &rust_roots[file], name, &bindings)
                    }
                };
                let relation = if fact.relation == Relation::Calls && graph.test_node(from) {
                    Relation::Tests
                } else {
                    fact.relation
                };
                if let Some(to) = to {
                    if from != to {
                        let verified = fact.relation == Relation::Imports
                            && to.symbol.is_none()
                            && matches!(&fact.target, Target::Import { path, .. } if path.starts_with('.') && path.ends_with(".ts"));
                        graph.edges.insert(Edge {
                            from,
                            to,
                            relation,
                            at: fact.at,
                            provenance: "ast",
                            confidence: if verified { "verified" } else { "possible" },
                        });
                    }
                } else {
                    let reason = if fact.relation == Relation::Imports {
                        "The module or alias could not be resolved to a unique indexed target."
                    } else {
                        "The target needs additional name or type resolution."
                    };
                    graph.add_unknown(from, relation, fact.at, reason);
                }
            }
        }
        Ok(graph)
    }

    fn test_node(&self, id: NodeId) -> bool {
        self.files[id.file].test
            || id.symbol.is_some_and(|symbol| {
                self.files[id.file].parsed.declarations[symbol].kind == "test"
            })
    }

    fn add_unknown(
        &mut self,
        from: NodeId,
        relation: Relation,
        range: SourceRange,
        reason: &'static str,
    ) {
        self.unknown
            .entry(from)
            .or_default()
            .push(UnknownDependency {
                reason,
                relation,
                confidence: "unknown",
                evidence: evidence(&self.files[from.file], range),
            });
    }

    fn resolve_import(
        &self,
        file: usize,
        root: &Path,
        spec: &str,
        member: Option<&str>,
    ) -> Option<NodeId> {
        if self.files[file].language == Language::Rust {
            self.rust_target(file, root, spec)
        } else {
            let source = Path::new(&self.files[file].path);
            let path = ts_import(source.parent()?, spec)?;
            let file = unique(self.ts_candidates(&path).into_iter())?;
            match member {
                Some(name) => self.declarations.get(&(file, name)).copied().flatten(),
                None => Some(NodeId::file(file)),
            }
        }
    }

    fn resolve_name(
        &self,
        file: usize,
        root: &Path,
        name: &str,
        bindings: &Bindings<'_>,
    ) -> Option<NodeId> {
        if let Some(binding) = bindings.get(&(file, name)) {
            return *binding;
        }
        if let Some(declaration) = self.declarations.get(&(file, name)) {
            return *declaration;
        }
        let separator = if self.files[file].language == Language::Rust {
            "::"
        } else {
            "."
        };
        if let Some((namespace, member)) = name.split_once(separator)
            && let Some(Some(module)) = bindings.get(&(file, namespace))
            && module.symbol.is_none()
        {
            return self
                .declarations
                .get(&(module.file, member))
                .copied()
                .flatten();
        }
        if self.files[file].language == Language::Rust && name.contains("::") {
            return self.rust_target(file, root, name);
        }
        None
    }

    fn rust_target(&self, file: usize, root: &Path, name: &str) -> Option<NodeId> {
        let mut parts = name.split("::").peekable();
        let first = *parts.peek()?;
        let mut home = root.to_path_buf();
        match first {
            "crate" => {
                parts.next();
            }
            "self" | "super" => {
                home = current_rust_module(&self.files[file].path)?;
                if first == "self" {
                    parts.next();
                }
                while parts.peek() == Some(&"super") {
                    if home == root || !home.pop() {
                        return None;
                    }
                    parts.next();
                }
            }
            _ => {}
        }
        let components: Vec<_> = parts.collect();
        if components
            .iter()
            .any(|part| part.is_empty() || part.contains('.'))
        {
            return None;
        }
        let mut path = home.clone();
        path.extend(components.iter());
        let module = unique(self.rust_candidates(&path, root).into_iter()).map(NodeId::file);
        let member = components.last().and_then(|member| {
            path.pop();
            let mut files = self.rust_candidates(&path, root);
            if path == current_rust_module(&self.files[file].path)? && !files.contains(&file) {
                files.push(file);
            }
            unique(
                files
                    .into_iter()
                    .filter_map(|file| self.declarations.get(&(file, *member)).copied().flatten()),
            )
        });
        match (member, module) {
            (Some(_), Some(_)) => None,
            (member, module) => member.or(module),
        }
    }

    fn rust_candidates(&self, path: &Path, root: &Path) -> Vec<usize> {
        let candidates = if path == root {
            [root.join("lib.rs"), root.join("main.rs")]
        } else {
            [path.with_extension("rs"), path.join("mod.rs")]
        };
        candidates
            .iter()
            .filter_map(|path| self.file_id(path))
            .collect()
    }

    fn ts_candidates(&self, path: &Path) -> Vec<usize> {
        if let Some(file) = self.file_id(path) {
            return vec![file];
        }
        let mut candidates = BTreeSet::new();
        for extension in ["ts", "tsx", "mts", "cts"] {
            let base = match path.extension().and_then(|extension| extension.to_str()) {
                Some("js" | "jsx" | "mjs" | "cjs") => path.with_extension(extension),
                Some(_) => continue,
                None => PathBuf::from(format!("{}.{extension}", path.display())),
            };
            candidates.extend(self.file_id(&base));
            candidates.extend(self.file_id(&path.join(format!("index.{extension}"))));
        }
        candidates.into_iter().collect()
    }

    fn file_id(&self, path: &Path) -> Option<usize> {
        self.paths.get(path.to_str()?).copied()
    }

    pub fn by_path(&self, path: &str) -> Option<usize> {
        self.paths.get(path).copied()
    }

    pub fn add_semantic(
        &mut self,
        target: NodeId,
        relation: Relation,
        definition: bool,
        file: usize,
        range: SourceRange,
    ) -> bool {
        let symbol = self.files[file]
            .parsed
            .declarations
            .iter()
            .enumerate()
            .filter(|(_, decl)| {
                (decl.extent.start_byte..decl.extent.end_byte).contains(&range.start_byte)
            })
            .min_by_key(|(_, decl)| decl.extent.end_byte - decl.extent.start_byte)
            .map(|(index, _)| index);
        let location = NodeId { file, symbol };
        let (from, to, at) = if definition {
            let Some(symbol) = target.symbol else {
                return false;
            };
            (
                target,
                location,
                self.files[target.file].parsed.declarations[symbol].at,
            )
        } else {
            (location, target, range)
        };
        if from == to {
            return false;
        }
        self.edges.insert(Edge {
            from,
            to,
            relation,
            at,
            provenance: "lsp",
            confidence: "verified",
        })
    }

    pub fn select(&self, root: &Path, target: &str) -> Result<NodeId, RunError> {
        let (path, line) = target
            .rsplit_once(':')
            .and_then(|(path, line)| line.parse::<usize>().ok().map(|line| (path, Some(line))))
            .unwrap_or((target, None));
        if let Some(file) =
            relative_path(root, Path::new(path)).and_then(|path| self.file_id(&path))
        {
            let Some(line) = line else {
                return Ok(NodeId::file(file));
            };
            let parsed = &self.files[file].parsed;
            if line == 0 || line > parsed.line_count {
                return Err(RunError::invalid(
                    "target_not_found",
                    "The selected line is outside the indexed file.",
                ));
            }
            let found = parsed
                .declarations
                .iter()
                .enumerate()
                .filter(|(_, decl)| (decl.extent.start_line..=decl.extent.end_line).contains(&line))
                .min_by_key(|(_, decl)| {
                    (
                        usize::from(decl.at.start_line != line),
                        decl.extent.end_byte - decl.extent.start_byte,
                    )
                })
                .map(|(index, _)| index);
            return Ok(NodeId {
                file,
                symbol: found,
            });
        }
        let mut matches = self.files.iter().enumerate().flat_map(|(file, entry)| {
            entry
                .parsed
                .declarations
                .iter()
                .enumerate()
                .filter(move |(_, decl)| decl.name == target)
                .map(move |(symbol, _)| NodeId {
                    file,
                    symbol: Some(symbol),
                })
        });
        let Some(found) = matches.next() else {
            return Err(RunError::invalid(
                "target_not_found",
                "No eligible source file or symbol matched the target.",
            ));
        };
        if matches.next().is_some() {
            return Err(RunError::invalid(
                "ambiguous_symbol",
                "The symbol has multiple declarations. Use a project-relative path and line.",
            ));
        }
        Ok(found)
    }

    pub fn trace(&self, target: NodeId, direction: Direction, depth: u8) -> ImpactReport {
        let mut visited = BTreeSet::from([target]);
        let (incoming, outgoing, mut truncated) = match direction {
            Direction::Incoming => {
                let (edges, truncated) = self.walk(target, depth, true, &mut visited);
                (edges, Vec::new(), truncated)
            }
            Direction::Outgoing => {
                let (edges, truncated) = self.walk(target, depth, false, &mut visited);
                (Vec::new(), edges, truncated)
            }
            Direction::Both => {
                let (incoming, limited_in) = self.walk(target, depth, true, &mut visited);
                let (outgoing, limited_out) = self.walk(target, depth, false, &mut visited);
                (incoming, outgoing, limited_in || limited_out)
            }
        };
        let mut unknown = Vec::new();
        for (owner, entries) in &self.unknown {
            if visited.contains(owner) || (owner.symbol.is_none() && owner.file == target.file) {
                for item in entries {
                    if unknown.len() == MAX_RESULT_EDGES {
                        truncated = true;
                        break;
                    }
                    unknown.push(UnknownDependency {
                        evidence: evidence(&self.files[owner.file], item.evidence.range),
                        reason: item.reason,
                        relation: item.relation,
                        confidence: "unknown",
                    });
                }
            }
        }
        let mut coverage = vec![
            "Syntax-based symbol links are possible dependencies. Use semantic evidence to confirm name binding.",
            "External consumers, generated code, and runtime dispatch can extend this impact.",
        ];
        if self.files.iter().any(|file| file.parsed.syntax_errors) {
            coverage
                .push("Some indexed sources have syntax errors, so extraction can be incomplete.");
        }
        ImpactReport {
            project: String::new(),
            index_revision: String::new(),
            target: self.node(target),
            direction,
            depth,
            incoming,
            outgoing,
            unknown,
            coverage,
            truncated,
        }
    }

    fn walk(
        &self,
        target: NodeId,
        depth: u8,
        reverse: bool,
        visited: &mut BTreeSet<NodeId>,
    ) -> (Vec<ImpactEdge>, bool) {
        let mut adjacency: BTreeMap<NodeId, Vec<&Edge>> = BTreeMap::new();
        for edge in &self.edges {
            let id = if reverse { edge.to } else { edge.from };
            adjacency.entry(id).or_default().push(edge);
            if id.symbol.is_some() {
                adjacency
                    .entry(NodeId::file(id.file))
                    .or_default()
                    .push(edge);
            }
        }
        let mut seen = BTreeSet::from([target]);
        let mut queue = VecDeque::from([(target, 0)]);
        let mut results = Vec::new();
        let mut emitted = BTreeSet::new();
        while let Some((node, distance)) = queue.pop_front() {
            if distance >= depth {
                continue;
            }
            for edge in adjacency.get(&node).into_iter().flatten() {
                if emitted.contains(edge) {
                    continue;
                }
                if results.len() == MAX_RESULT_EDGES {
                    return (results, true);
                }
                emitted.insert(*edge);
                let next = if reverse { edge.from } else { edge.to };
                if seen.insert(next) {
                    queue.push_back((next, distance + 1));
                }
                visited.insert(edge.from);
                visited.insert(edge.to);
                results.push(ImpactEdge {
                    from: self.node(edge.from),
                    to: self.node(edge.to),
                    relation: edge.relation,
                    evidence: evidence(&self.files[edge.from.file], edge.at),
                    provenance: edge.provenance,
                    confidence: edge.confidence,
                });
            }
        }
        (results, false)
    }

    fn node(&self, node: NodeId) -> ImpactNode {
        let file = &self.files[node.file];
        let declaration = node.symbol.map(|index| &file.parsed.declarations[index]);
        ImpactNode {
            path: file.path.clone(),
            name: declaration.map_or_else(|| file.path.clone(), |decl| decl.name.clone()),
            kind: declaration.map_or("file", |decl| decl.kind),
            line: declaration.map(|decl| decl.at.start_line),
        }
    }
}

fn evidence(file: &File, range: SourceRange) -> Evidence {
    Evidence {
        path: file.path.clone(),
        sha256: file.sha256.clone(),
        range,
    }
}

fn remember<'a>(map: &mut Bindings<'a>, file: usize, name: &'a str, id: NodeId) {
    map.entry((file, name))
        .and_modify(|old| {
            if *old != Some(id) {
                *old = None;
            }
        })
        .or_insert(Some(id));
}

fn unique<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

fn rust_root(path: &Path, manifests: &[String]) -> PathBuf {
    for ancestor in path.parent().into_iter().flat_map(Path::ancestors) {
        let manifest = ancestor.join("Cargo.toml");
        if manifests
            .iter()
            .any(|candidate| Path::new(candidate) == manifest)
        {
            return ancestor.join("src");
        }
    }
    if path.starts_with("src") {
        PathBuf::from("src")
    } else {
        PathBuf::new()
    }
}

fn current_rust_module(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    let parent = path.parent()?;
    match path.file_stem()?.to_str()? {
        "lib" | "main" | "mod" => Some(parent.to_path_buf()),
        stem => Some(parent.join(stem)),
    }
}

fn ts_import(base: &Path, import: &str) -> Option<PathBuf> {
    if !(import.starts_with("./") || import.starts_with("../")) {
        return None;
    }
    module_path(base, import)
}
