//! Lexical resolution of receivers named in qualified API citations.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

type Name = Vec<String>;

/// The public names of the workspace's crates, each crate read when first asked for.
pub(super) struct Apis {
    /// The `src` directory of each crate, by its library's name (its package name
    /// with `_` for `-`).
    sources: BTreeMap<String, PathBuf>,
    read: BTreeMap<String, Api>,
}

impl Apis {
    pub(super) fn new(root: &Path) -> Self {
        let sources = std::fs::read_dir(root.join("crates"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let text = std::fs::read_to_string(entry.path().join("Cargo.toml")).ok()?;
                let manifest = crate::toml::parse(&text).ok()?;
                let name = manifest.get("package")?.get("name")?.as_str()?;
                Some((name.replace('-', "_"), entry.path().join("src")))
            })
            .collect();
        Self {
            sources,
            read: BTreeMap::new(),
        }
    }

    pub(super) fn source(&self, package: &str) -> Option<&Path> {
        self.sources.get(package).map(PathBuf::as_path)
    }

    pub(super) fn get(&mut self, package: &str) -> Option<&Api> {
        let source = self.sources.get(package)?;
        Some(
            self.read
                .entry(package.to_owned())
                .or_insert_with(|| Api::read(source)),
        )
    }

    /// Whether some crate has a public item whose path ends in `path`, as in
    /// `ReaderConfig::format` for `triergon_mpegts::ReaderConfig::format`.
    pub(super) fn any_ends_in(&mut self, path: &str) -> bool {
        let packages: Vec<String> = self.sources.keys().cloned().collect();
        packages
            .iter()
            .any(|package| self.get(package).is_some_and(|api| api.ends_in(path)))
    }
}

#[derive(Default)]
pub(super) struct Api {
    bindings: BTreeMap<Name, Binding>,
    public_names: BTreeSet<Name>,
    implementations: Vec<(Name, Name, BTreeSet<String>)>,
}

struct Binding {
    public: bool,
    item: Item,
}

enum Item {
    Module,
    Type(BTreeSet<String>),
    Alias(Name),
    Other,
}

impl Api {
    pub(super) fn read(source: &Path) -> Self {
        let mut api = Self::default();
        api.file(&source.join("lib.rs"), source, &[]);
        api
    }

    pub(super) fn names_public_item(&self, path: &str) -> bool {
        match path.rsplit_once("::") {
            Some((owner, item)) => self.associated(owner, item),
            None => self.public_binding(&[], path),
        }
    }

    pub(super) fn associated(&self, owner: &str, item: &str) -> bool {
        let Some(owner) = self.resolve(
            &[],
            &owner.split("::").map(str::to_owned).collect::<Vec<_>>(),
            true,
            0,
        ) else {
            return false;
        };
        match &self.bindings[&owner].item {
            Item::Module => self.public_binding(&owner, item),
            Item::Type(members) => {
                members.contains(item)
                    || self
                        .implementations
                        .iter()
                        .any(|(scope, receiver, members)| {
                            members.contains(item)
                                && self.resolve(scope, receiver, false, 0).as_ref() == Some(&owner)
                        })
            }
            _ => false,
        }
    }

    /// Whether a public item's path ends in `path`, an owner and its item.
    fn ends_in(&self, path: &str) -> bool {
        let Some((owner, item)) = path.rsplit_once("::") else {
            return false;
        };
        let owner: Vec<&str> = owner.split("::").collect();
        self.public_names
            .iter()
            .filter(|name| {
                name.len() >= owner.len()
                    && name[name.len() - owner.len()..]
                        .iter()
                        .map(String::as_str)
                        .eq(owner.iter().copied())
            })
            .any(|name| self.associated(&name.join("::"), item))
    }

    fn public_binding(&self, scope: &[String], item: &str) -> bool {
        self.public_names.contains(&child(scope, item))
    }

    fn resolve(
        &self,
        scope: &[String],
        names: &[String],
        public: bool,
        hops: usize,
    ) -> Option<Name> {
        let (head, tail) = names.split_first()?;
        if hops > 64 {
            return None;
        }
        match head.as_str() {
            "crate" if !public => return self.resolve(&[], tail, false, hops + 1),
            "self" if !public => return self.resolve(scope, tail, false, hops + 1),
            "super" if !public => {
                return self.resolve(scope.split_last()?.1, tail, false, hops + 1);
            }
            _ => {}
        }
        let name = child(scope, head);
        let binding = self.bindings.get(&name)?;
        if public && !binding.public {
            return None;
        }
        match &binding.item {
            Item::Alias(target) => {
                let base = self.resolve(scope, target, false, hops + 1)?;
                if tail.is_empty() {
                    Some(base)
                } else if matches!(self.bindings[&base].item, Item::Module) {
                    self.resolve(&base, tail, public, hops + 1)
                } else {
                    None
                }
            }
            _ if tail.is_empty() => Some(name),
            Item::Module => self.resolve(&name, tail, public, hops + 1),
            _ => None,
        }
    }

    fn file(&mut self, file: &Path, directory: &Path, scope: &[String]) {
        if let Ok(text) = std::fs::read_to_string(file) {
            self.module(&tokens(&text), directory, scope);
        }
    }

    fn module(&mut self, source: &[&str], directory: &Path, scope: &[String]) {
        for (header, body) in declarations(source) {
            if unresolved_declaration(header) {
                continue;
            }
            let (public, header) = visibility(header);
            let [kind, rest @ ..] = header else { continue };
            match (*kind, rest) {
                ("mod", [name]) if ident(name) => {
                    let name = child(scope, name);
                    self.insert(name.clone(), public, Item::Module);
                    let subdirectory = directory.join(name.last().expect("module has its name"));
                    if let Some(source) = body {
                        self.module(source, &subdirectory, &name);
                    } else {
                        let file = subdirectory.with_extension("rs");
                        if file.is_file() {
                            self.file(&file, &subdirectory, &name);
                        } else {
                            self.file(&subdirectory.join("mod.rs"), &subdirectory, &name);
                        }
                    }
                }
                ("type", [name, rest @ ..]) if ident(name) => {
                    let rest = without_parameters(rest);
                    if let Some(["=", target @ ..]) = rest
                        && let Some(target) = receiver(target)
                    {
                        self.insert(child(scope, name), public, Item::Alias(target));
                    }
                }
                ("use", path) => {
                    imports(path, &[], &mut |name, target| {
                        self.insert(child(scope, name), public, Item::Alias(target));
                    });
                }
                ("impl", header) => {
                    // The items of a trait's implementation have the trait's visibility.
                    let implementor = header
                        .windows(2)
                        .rposition(|pair| pair[0] == "for" && pair[1] != "<");
                    let (header, of_trait) = match implementor {
                        Some(at) => (&header[at + 1..], true),
                        None => (header, false),
                    };
                    if let (Some(receiver), Some(body)) = (receiver(header), body) {
                        let members = declarations(body)
                            .filter(|(decl, _)| !unresolved_declaration(decl))
                            .filter_map(|(decl, _)| {
                                let (public, decl) = visibility(decl);
                                (public || of_trait)
                                    .then(|| method(decl))
                                    .flatten()
                                    .map(str::to_owned)
                            })
                            .collect();
                        self.implementations
                            .push((scope.to_vec(), receiver, members));
                    }
                }
                ("struct" | "union" | "enum" | "trait", [name, ..]) if ident(name) => {
                    let members = match (*kind, body) {
                        ("trait", Some(body)) => declarations(body)
                            .filter(|(decl, _)| !unresolved_declaration(decl))
                            .filter_map(|(decl, _)| method(decl).map(str::to_owned))
                            .collect(),
                        (kind, Some(body)) => list(body)
                            .filter(|field| !unresolved_declaration(field))
                            .filter_map(|part| {
                                let (public, part) = visibility(part);
                                let name = part.first().copied()?;
                                ((public || kind == "enum") && ident(name)).then(|| name.to_owned())
                            })
                            .collect(),
                        (_, None) => BTreeSet::new(),
                    };
                    self.insert(child(scope, name), public, Item::Type(members));
                }
                _ => {
                    if let Some(name) = method(header) {
                        self.insert(child(scope, name), public, Item::Other);
                    }
                }
            }
        }
    }

    fn insert(&mut self, name: Name, public: bool, item: Item) {
        if public {
            self.public_names.insert(name.clone());
        }
        // A function or its re-export may have the same name as a module.
        if matches!(item, Item::Alias(_) | Item::Other)
            && self
                .bindings
                .get(&name)
                .is_some_and(|binding| matches!(binding.item, Item::Module | Item::Type(_)))
        {
            return;
        }
        self.bindings.insert(name, Binding { public, item });
    }
}

fn child(scope: &[String], name: &str) -> Name {
    scope.iter().cloned().chain([name.to_owned()]).collect()
}

fn method<'a>(mut header: &[&'a str]) -> Option<&'a str> {
    while let ["async" | "unsafe", ..] | ["const", "fn" | "unsafe", ..] = header {
        header = &header[1..];
    }
    match header {
        ["static", "mut", name, ..] if ident(name) => Some(name),
        ["fn" | "const" | "static" | "type", name, ..] if ident(name) => Some(name),
        _ => None,
    }
}

fn unresolved_declaration(mut tokens: &[&str]) -> bool {
    while let ["#", rest @ ..] = tokens {
        let rest = rest.strip_prefix(&["!"]).unwrap_or(rest);
        let Some((attribute, remaining)) = group(rest) else {
            break;
        };
        // An explicit path cannot be resolved from the conventional module file.
        if attribute == ["cfg", "(", "test", ")"] || matches!(attribute, ["path", "=", ..]) {
            return true;
        }
        tokens = remaining;
    }
    false
}

fn without_parameters<'a, 'b>(tokens: &'a [&'b str]) -> Option<&'a [&'b str]> {
    if tokens.first() == Some(&"<") {
        Some(group(tokens)?.1)
    } else {
        Some(tokens)
    }
}

fn receiver(header: &[&str]) -> Option<Name> {
    let (name, rest) = path(without_parameters(header)?);
    let rest = without_parameters(rest)?;
    (!name.is_empty() && (rest.is_empty() || rest.first() == Some(&"where"))).then_some(name)
}

fn path<'a, 'b>(tokens: &'a [&'b str]) -> (Name, &'a [&'b str]) {
    let mut name = Vec::new();
    let mut rest = tokens;
    while let [segment, tail @ ..] = rest {
        if !ident(segment) {
            break;
        }
        name.push((*segment).to_owned());
        rest = tail;
        if let ["::", after @ ..] = rest {
            rest = after;
        } else {
            break;
        }
    }
    (name, rest)
}

fn imports(tokens: &[&str], prefix: &[String], visit: &mut impl FnMut(&str, Name)) {
    let (mut name, rest) = path(tokens);
    if matches!(rest, ["{", ..]) {
        let prefix: Vec<_> = prefix.iter().cloned().chain(name).collect();
        if let Some((contents, [])) = group(rest) {
            for branch in list(contents) {
                imports(branch, &prefix, visit);
            }
        }
        return;
    }
    if name.as_slice() == ["self"] && !prefix.is_empty() {
        name.clear();
    }
    let target: Vec<_> = prefix.iter().cloned().chain(name).collect();
    match rest {
        [] => {
            if let Some(last) = target.last().cloned() {
                visit(&last, target);
            }
        }
        ["as", alias] if ident(alias) => visit(alias, target),
        _ => {}
    }
}

fn visibility<'a, 'b>(mut tokens: &'a [&'b str]) -> (bool, &'a [&'b str]) {
    while let ["#", rest @ ..] = tokens {
        let rest = rest.strip_prefix(&["!"]).unwrap_or(rest);
        let Some((_, rest)) = group(rest) else { break };
        tokens = rest;
    }
    match tokens {
        ["pub", "(", ..] => (false, group(&tokens[1..]).map_or(&[], |(_, rest)| rest)),
        ["pub", rest @ ..] => (true, rest),
        _ => (false, tokens),
    }
}

fn declarations<'a, 'b>(mut tokens: &'a [&'b str]) -> impl Iterator<Item = Declaration<'a, 'b>> {
    std::iter::from_fn(move || {
        let start = tokens;
        let is_use = visibility(tokens).1.first() == Some(&"use");
        while let [head, rest @ ..] = tokens {
            let header = &start[..start.len() - tokens.len()];
            match *head {
                ";" => {
                    tokens = rest;
                    return Some((header, None));
                }
                "{" if !is_use => {
                    let (body, rest) = group(tokens)?;
                    tokens = rest.strip_prefix(&[";"]).unwrap_or(rest);
                    return Some((header, Some(body)));
                }
                "(" | "[" | "{" | "<" => {
                    tokens = group(tokens).map_or(rest, |(_, after)| after);
                }
                _ => tokens = rest,
            }
        }
        None
    })
}

type Declaration<'a, 'b> = (&'a [&'b str], Option<&'a [&'b str]>);

fn list<'a, 'b>(mut tokens: &'a [&'b str]) -> impl Iterator<Item = &'a [&'b str]> {
    std::iter::from_fn(move || {
        if tokens.is_empty() {
            return None;
        }
        let start = tokens;
        while let [head, rest @ ..] = tokens {
            if *head == "," {
                let field = &start[..start.len() - tokens.len()];
                tokens = rest;
                return Some(field);
            }
            tokens = group(tokens).map_or(rest, |(_, after)| after);
        }
        Some(start)
    })
}

fn group<'a, 'b>(tokens: &'a [&'b str]) -> Option<(&'a [&'b str], &'a [&'b str])> {
    let (open, rest) = tokens.split_first()?;
    let close = match *open {
        "(" => ")",
        "[" => "]",
        "{" => "}",
        "<" => ">",
        _ => return None,
    };
    let mut tail = rest;
    while let [token, after @ ..] = tail {
        if *token == close {
            return Some((&rest[..rest.len() - tail.len()], after));
        }
        if matches!(*token, "(" | "[" | "{") || (*open == "<" && *token == "<") {
            tail = group(tail)?.1;
        } else {
            tail = after;
        }
    }
    None
}

fn ident(text: &str) -> bool {
    text.as_bytes()
        .first()
        .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_')
}

fn tokens(mut text: &str) -> Vec<&str> {
    let mut words = Vec::new();
    while let Some(first) = text.chars().next() {
        if first.is_whitespace() {
            text = text.trim_start();
        } else if text.starts_with("//") {
            text = text.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(mut rest) = text.strip_prefix("/*") {
            let mut depth = 1;
            while depth != 0 {
                let Some(at) = rest.find("/*").into_iter().chain(rest.find("*/")).min() else {
                    rest = "";
                    break;
                };
                depth = if rest[at..].starts_with("/*") {
                    depth + 1
                } else {
                    depth - 1
                };
                rest = &rest[at + 2..];
            }
            text = rest;
        } else if let Some(rest) = literal(text) {
            words.push("<literal>");
            text = rest;
        } else {
            let width = if first.is_ascii_alphanumeric() || first == '_' {
                text.find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(text.len())
            } else if ["::", "->", "=>"]
                .iter()
                .any(|prefix| text.starts_with(prefix))
            {
                2
            } else {
                first.len_utf8()
            };
            words.push(&text[..width]);
            text = &text[width..];
        }
    }
    words
}

fn literal(text: &str) -> Option<&str> {
    let bare = text
        .strip_prefix('b')
        .or_else(|| text.strip_prefix('c'))
        .unwrap_or(text);
    if let Some(raw) = bare.strip_prefix('r') {
        let tail = raw.trim_start_matches('#');
        if let Some(body) = tail.strip_prefix('"') {
            let suffix = &raw[..raw.len() - tail.len()];
            return Some(
                body.match_indices('"')
                    .find_map(|(i, _)| body[i + 1..].strip_prefix(suffix))
                    .unwrap_or(""),
            );
        }
    }
    let mut chars = bare.char_indices();
    let (_, quote @ ('\'' | '"')) = chars.next()? else {
        return None;
    };
    let mut escaped = false;
    for (at, character) in chars {
        if !escaped && character == quote {
            return Some(&bare[at + 1..]);
        }
        // An initial apostrophe followed by an identifier without a closing
        // apostrophe is a lifetime; leave it in the token stream.
        if quote == '\'' && !escaped && at > 1 && !bare[1..].starts_with('\\') {
            return None;
        }
        escaped = character == '\\' && !escaped;
    }
    (quote == '"').then_some("")
}
