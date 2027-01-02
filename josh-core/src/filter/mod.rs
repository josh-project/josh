use super::*;
use anyhow::{Context, anyhow};
use gix_object::bstr::BString;
pub use josh_filter::check_experimental_features_enabled;
pub use josh_filter::experimental_features_enabled;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::str::FromStr;

// Re-export from josh-filter
pub use josh_filter::filter::MESSAGE_MATCH_ALL_REGEX;
pub use josh_filter::filter::index;
pub use josh_filter::filter::reachable_roots;
pub use josh_filter::filter::sequence_number;
pub use josh_filter::filter::squash_to_rev;
use josh_filter::flang::parse::UnresolvedObjectExpression;
pub use josh_filter::flang::parse::{ObjectKind, ObjectResolver, parse};
pub use josh_filter::opt;
pub use josh_filter::opt::invert;
pub use josh_filter::persist::{peel_filter, peel_op, to_filter, to_op, to_ops};
pub use josh_filter::{Filter, InsertContent, Op, RevMatch};
pub use josh_filter::{as_file, format_workspace, pretty, spec};

mod object_deref;
pub mod text;
pub mod tree;
/// Resolves contextual revision expressions relative to one input commit.
///
/// Named bindings are optional. Without them, normal stored filters can use
/// input-relative expressions while named primaries remain unset and may fall
/// back to an input-relative arm.
pub struct RevisionObjectResolver<'a> {
    transaction: &'a cache::Transaction,
    input: gix_hash::ObjectId,
    bindings: Option<&'a BTreeMap<String, gix_hash::ObjectId>>,
}

impl<'a> RevisionObjectResolver<'a> {
    pub fn new(transaction: &'a cache::Transaction, input: gix_hash::ObjectId) -> Self {
        Self {
            transaction,
            input,
            bindings: None,
        }
    }

    pub fn with_bindings(mut self, bindings: &'a BTreeMap<String, gix_hash::ObjectId>) -> Self {
        self.bindings = Some(bindings);
        self
    }

    fn parent(
        &self,
        commit_id: gix_hash::ObjectId,
        parent_number: usize,
        binding: &str,
    ) -> anyhow::Result<gix_hash::ObjectId> {
        let commit =
            objects::CommitData::read(self.transaction.odb(), commit_id).with_context(|| {
                format!("revision `{binding}` reached unreadable commit {commit_id}")
            })?;
        commit.parent_ids().nth(parent_number - 1).ok_or_else(|| {
            anyhow!("revision `{binding}` has no parent {parent_number} at commit {commit_id}")
        })
    }
}

impl ObjectResolver for RevisionObjectResolver<'_> {
    fn resolve(
        &self,
        kind: ObjectKind,
        revision: &str,
    ) -> anyhow::Result<Option<gix_hash::ObjectId>> {
        let suffix_start = revision
            .find(|c| c == '^' || c == '~')
            .unwrap_or(revision.len());
        let (name, mut suffixes) = revision.split_at(suffix_start);
        let binding = if name.is_empty() { "input" } else { name };
        let mut commit_id = if name.is_empty() {
            self.input
        } else if let Some(commit_id) = self.bindings.and_then(|bindings| bindings.get(name)) {
            *commit_id
        } else {
            return Ok(None);
        };

        while !suffixes.is_empty() {
            let operator = suffixes.as_bytes()[0] as char;
            suffixes = &suffixes[1..];
            let digit_count = suffixes.bytes().take_while(u8::is_ascii_digit).count();
            let digits = &suffixes[..digit_count];
            suffixes = &suffixes[digit_count..];
            let count = if digits.is_empty() {
                1
            } else {
                digits.parse::<usize>().context("invalid ancestry count")?
            };

            match operator {
                '^' if count == 0 => {}
                '^' => commit_id = self.parent(commit_id, count, binding)?,
                '~' => {
                    for _ in 0..count {
                        commit_id = self.parent(commit_id, 1, binding)?;
                    }
                }
                _ => unreachable!("parser only passes validated ancestry suffixes"),
            }
        }

        match kind {
            ObjectKind::Commit => Ok(Some(commit_id)),
            ObjectKind::Tree => {
                let commit = objects::CommitData::read(self.transaction.odb(), commit_id)
                    .with_context(|| {
                        format!("revision `{binding}` reached unreadable commit {commit_id}")
                    })?;
                Ok(Some(commit.tree_id()?))
            }
        }
    }
}

pub fn as_tree(
    transaction: &cache::Transaction,
    filter: Filter,
) -> anyhow::Result<gix_hash::ObjectId> {
    josh_filter::persist::as_tree(transaction.odb(), filter)
}

pub fn from_tree(
    transaction: &cache::Transaction,
    tree_oid: gix_hash::ObjectId,
) -> anyhow::Result<Filter> {
    josh_filter::persist::from_tree(transaction.odb(), tree_oid)
}

/// A signature override for `rewrite_commit`.
#[derive(Debug, Clone)]
pub enum SigRewrite {
    /// Re-serialize the signature from this name/email pair, keeping the base
    /// commit's timestamp (`:author`/`:committer`, whose specs carry no time).
    NameEmail(BString, BString),
    /// Raw signature field bytes, transplanted verbatim -- timestamp included,
    /// nothing parsed (the squash path copying the squash-result's signature).
    Raw(BString),
}

/// A pending commit rewrite in plain oid currency: the tree the rewritten commit will
/// point at, the base commit it derives from, and the metadata overrides. Tree objects are
/// never loaded on its behalf -- consumers read the tree through the transaction facade
/// when (and only when) they need its contents.
#[derive(Debug, Clone)]
pub struct Rewrite {
    tree: gix_hash::ObjectId,
    commit: gix_hash::ObjectId,
    pub author: Option<SigRewrite>,
    pub committer: Option<SigRewrite>,
    pub message: Option<BString>,
}

impl Rewrite {
    pub fn from_tree(tree: gix_hash::ObjectId) -> Self {
        Rewrite {
            tree,
            author: None,
            commit: gix_hash::ObjectId::null(gix_hash::Kind::Sha1),
            committer: None,
            message: None,
        }
    }

    pub fn from_tree_with_metadata(
        tree: gix_hash::ObjectId,
        author: Option<SigRewrite>,
        committer: Option<SigRewrite>,
        message: Option<BString>,
    ) -> Self {
        Rewrite {
            tree,
            author,
            commit: gix_hash::ObjectId::null(gix_hash::Kind::Sha1),
            committer,
            message,
        }
    }

    /// The metadata slots stay `None`: rewrite_commit keeps the base commit's raw
    /// signature and message bytes verbatim unless a filter overrides them, so the
    /// commit's author/committer/message are never parsed on the passthrough path.
    /// Only the tree id is taken from the header -- nothing validates the tree object
    /// here; a missing tree surfaces at the first actual tree read.
    pub fn from_commit_data(commit: &objects::CommitData) -> anyhow::Result<Self> {
        Ok(Rewrite {
            tree: commit.tree_id()?,
            commit: commit.id(),
            author: None,
            committer: None,
            message: None,
        })
    }

    pub fn with_author(self, author: (BString, BString)) -> Self {
        Rewrite {
            author: Some(SigRewrite::NameEmail(author.0, author.1)),
            ..self
        }
    }

    pub fn with_committer(self, committer: (BString, BString)) -> Self {
        Rewrite {
            committer: Some(SigRewrite::NameEmail(committer.0, committer.1)),
            ..self
        }
    }

    pub fn with_message(self, message: BString) -> Self {
        Rewrite {
            message: Some(message),
            ..self
        }
    }

    pub fn with_tree(self, tree: gix_hash::ObjectId) -> Self {
        Rewrite { tree, ..self }
    }

    pub fn tree_id(&self) -> gix_hash::ObjectId {
        self.tree
    }
}

pub use josh_filter::compose;

pub fn src_path(filter: Filter) -> std::path::PathBuf {
    src_path2(&peel_op(filter))
}

fn src_path2(op: &Op) -> std::path::PathBuf {
    normalize_path(&match op {
        Op::Subdir(path) => path.to_owned(),
        Op::File(_, source_path) => source_path.to_owned(),
        Op::Chain(filters) => filters
            .iter()
            .fold(std::path::PathBuf::new(), |acc, f| acc.join(src_path(*f))),
        _ => std::path::PathBuf::new(),
    })
}

pub fn dst_path(filter: Filter) -> std::path::PathBuf {
    dst_path2(&peel_op(filter))
}

fn dst_path2(op: &Op) -> std::path::PathBuf {
    normalize_path(&match op {
        Op::Prefix(path) => path.to_owned(),
        Op::File(dest_path, _) => dest_path.to_owned(),
        Op::Chain(filters) => filters
            .iter()
            .rev()
            .fold(std::path::PathBuf::new(), |acc, f| acc.join(dst_path(*f))),
        _ => std::path::PathBuf::new(),
    })
}

/// Fully flatten a (possibly nested) chain filter into an ordered list of
/// primitive (non-chain) steps with their accumulated metadata.
///
/// The outer `Meta` of a chain is merged into each step before recursing.
/// When a step is itself a meta-wrapped chain the process repeats,
/// accumulating metadata all the way down to the leaf filters.
///
/// This makes all intermediate cache-key filters visible so they can be stored
/// as git refs for the distributed cache.
///
/// Examples:
/// ```text
/// Chain([A, B, C])
///   → [A, B, C]
///
/// Meta(m, Chain([A, B, C]))
///   → [Meta(m,A), Meta(m,B), Meta(m,C)]
///
/// Meta(m1, Chain([Meta(m2, Chain([A, B])), C]))
///   → [Meta(m1∪m2,A), Meta(m1∪m2,B), Meta(m1,C)]
/// ```
pub fn flatten_chain(filter: Filter) -> Vec<Filter> {
    fn expand(
        filter: Filter,
        outer_meta: std::collections::BTreeMap<String, String>,
    ) -> Vec<Filter> {
        // Merge this filter's own meta with the outer meta.
        // The filter's own meta takes precedence (inner wins on key collision).
        let mut meta = filter.into_meta();
        for (k, v) in outer_meta {
            meta.entry(k).or_insert(v);
        }
        match peel_op(filter) {
            Op::Chain(steps) => steps
                .into_iter()
                .flat_map(|f| expand(f, meta.clone()))
                .collect(),
            _ => vec![propagate_meta(filter.peel(), &meta)],
        }
    }
    expand(filter, std::collections::BTreeMap::new())
}

fn propagate_meta(filter: Filter, meta: &std::collections::BTreeMap<String, String>) -> Filter {
    let mut f = filter;
    for (k, v) in meta {
        f = f.with_meta(k, v);
    }
    f
}

/// Calculate the filtered commit for `commit`. This can take some time if done
/// for the first time and thus should generally be done asynchronously.
pub fn apply_to_commit(
    filter: Filter,
    commit: gix_hash::ObjectId,
    transaction: &cache::Transaction,
) -> anyhow::Result<gix_hash::ObjectId> {
    let filter = opt::optimize(filter);
    loop {
        let filtered = apply_to_commit2(filter, commit, transaction)?;

        if let Some(id) = filtered {
            return Ok(id);
        }

        let missing = transaction.get_missing()?;

        let max_level = missing.last().map(|(w, _, _)| *w).unwrap_or(0);

        for (level, filter, input) in missing.iter().rev() {
            log::info!("MISSING {} {} {}", level, input, filter::spec(*filter));
        }

        for (level, filter, input) in missing.into_iter().rev() {
            if level != max_level {
                break;
            }
            transaction.set_nesting(level + 1);
            history::walk2(filter, input, transaction)?;
        }
    }
}

// Handle workspace.josh files that contain ":workspace=..." as their only filter as
// a "redirect" to that other workspace. We chain an exclude of the redirecting workspace
// in front to prevent infinite recursion.
fn resolve_workspace_redirect(
    transaction: &cache::Transaction,
    odb: &josh_memodb::Odb,
    reader: &tree::TreeReader,
    path: &Path,
) -> Option<(Filter, std::path::PathBuf)> {
    let f = parse(&tree::get_blob_at(
        transaction,
        odb,
        reader,
        &path.join("workspace.josh"),
    ))
    .unwrap_or_else(|_| to_filter(Op::Empty));

    if let Op::Workspace(p) = peel_op(f) {
        let inner = to_filter(Op::Exclude(Filter::new().file(path))).chain(f.peel());
        Some((propagate_meta(inner, &f.into_meta()), p))
    } else {
        None
    }
}

fn get_workspace(
    transaction: &cache::Transaction,
    odb: &josh_memodb::Odb,
    tree: gix_hash::ObjectId,
    input_commit: Option<gix_hash::ObjectId>,
    reader: &tree::TreeReader,
    path: &Path,
) -> anyhow::Result<Filter> {
    let definition = get_filter(
        transaction,
        odb,
        tree,
        input_commit,
        reader,
        &path.join("workspace.josh"),
    )?;
    let base = to_filter(Op::Subdir(path.to_owned()));
    Ok(compose(&[
        base.chain(Filter::new().file("workspace.josh")),
        compose(&[definition, base]),
    ]))
}

fn get_stored(
    transaction: &cache::Transaction,
    odb: &josh_memodb::Odb,
    tree: gix_hash::ObjectId,
    input_commit: Option<gix_hash::ObjectId>,
    reader: &tree::TreeReader,
    path: &Path,
) -> anyhow::Result<Filter> {
    let stored_path = path.with_added_extension("josh");
    let definition = get_filter(transaction, odb, tree, input_commit, reader, &stored_path)?;
    Ok(compose(&[Filter::new().file(stored_path), definition]))
}

fn get_starlark(
    transaction: &cache::Transaction,
    odb: &josh_memodb::Odb,
    tree: gix_hash::ObjectId,
    input_commit: Option<gix_hash::ObjectId>,
    reader: &tree::TreeReader,
    path: &Path,
    subfilter: Filter,
) -> anyhow::Result<Filter> {
    let star_path = path.with_added_extension("star");
    let script = tree::get_blob_at(transaction, odb, reader, &star_path);
    let filtered_tree = match apply(transaction, subfilter, Rewrite::from_tree(tree)) {
        Ok(rw) => rw.tree_id(),
        Err(error) if is_unresolved_revision(&error) => return Err(error),
        Err(_) => return Ok(to_filter(Op::Empty)),
    };
    match josh_starlark::evaluate(&script, filtered_tree, odb) {
        Ok(f) => legalize_stored(
            transaction,
            odb,
            compose(&[Filter::new().file(star_path), subfilter, f]),
            tree,
            input_commit,
            reader,
        ),
        Err(e) => {
            tracing::trace!("starlark evaluation failed: {}", e);
            Ok(to_filter(Op::Empty))
        }
    }
}

fn is_unresolved_revision(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<UnresolvedObjectExpression>())
}

/// Describe an unresolved revision without treating other filter errors as empty views.
pub fn unresolved_revision_warning(error: &anyhow::Error) -> Option<String> {
    is_unresolved_revision(error)
        .then(|| format!("Unresolvable revision expression; the whole view is empty: {error:#}"))
}

/// Diagnose the selected input, not every ancestor visited while filtering history.
pub fn compute_revision_warning(
    transaction: &cache::Transaction,
    filter: Filter,
    tree: gix_hash::ObjectId,
    input_commit: Option<gix_hash::ObjectId>,
) -> Option<String> {
    if !needs_legalization(filter) {
        return None;
    }
    let resolved = tree::read_tree(transaction, transaction.odb(), tree).and_then(|reader| {
        legalize_stored(
            transaction,
            transaction.odb(),
            filter,
            tree,
            input_commit,
            &reader,
        )
    });
    resolved
        .err()
        .and_then(|error| unresolved_revision_warning(&error))
}

/// Preserve legacy tolerance of invalid definitions, but never turn an unresolved revision
/// into a local empty filter: enclosing exclusions and compositions must see the failure.
fn tolerate_definition_error(result: anyhow::Result<Filter>) -> anyhow::Result<Filter> {
    match result {
        Err(error) if !is_unresolved_revision(&error) => Ok(to_filter(Op::Empty)),
        result => result,
    }
}

fn get_filter(
    transaction: &cache::Transaction,
    odb: &josh_memodb::Odb,
    tree: gix_hash::ObjectId,
    input_commit: Option<gix_hash::ObjectId>,
    reader: &tree::TreeReader,
    path: &Path,
) -> anyhow::Result<Filter> {
    let ws_path = normalize_path(path);
    let ws_id = match tree::get_path_entry_at(transaction, odb, reader, &ws_path) {
        Ok(Some(entry)) => entry.oid,
        _ => return Ok(to_filter(Op::Empty)),
    };
    if let Some(f) = transaction.memo().workspaces.get(&ws_id) {
        return Ok(f);
    }

    let cache_key = (ws_id, tree, input_commit);
    if let Some(f) = transaction.memo().contextual_workspaces.get(&cache_key) {
        return Ok(f);
    }

    let ws_blob = tree::blob_text(odb, ws_id);
    let parsed = parse(&ws_blob);
    let context_free = parsed
        .as_ref()
        .is_ok_and(|filter| !needs_legalization(*filter));
    let f = match (parsed, input_commit) {
        (Ok(f), _) => f,
        (Err(_), Some(input_commit)) => {
            let resolver = RevisionObjectResolver::new(transaction, input_commit);
            tolerate_definition_error(josh_filter::parse_with_resolver(&ws_blob, &resolver))
                .with_context(|| format!("failed to resolve definition `{}`", ws_path.display()))?
        }
        (Err(_), None) => to_filter(Op::Empty),
    };
    let f = tolerate_definition_error(legalize_stored(
        transaction,
        odb,
        f,
        tree,
        input_commit,
        reader,
    ))
    .with_context(|| format!("failed to resolve definition `{}`", ws_path.display()))?;
    let f = if invert(f).is_ok() {
        f
    } else {
        to_filter(Op::Empty)
    };

    if context_free {
        transaction.memo().workspaces.insert(ws_id, f);
    } else {
        transaction
            .memo()
            .contextual_workspaces
            .insert(cache_key, f);
    }
    Ok(f)
}

fn check_filter_predicate(filter: Filter, predicate: &impl Fn(&Op) -> bool) -> bool {
    let op = josh_filter::persist::to_op_ref(filter);
    if predicate(op) {
        return true;
    }

    match op {
        Op::Compose(filters) | Op::Chain(filters) => filters
            .iter()
            .copied()
            .any(|filter| check_filter_predicate(filter, predicate)),
        Op::Rev(filters) => filters
            .iter()
            .any(|(_, filter)| check_filter_predicate(*filter, predicate)),
        Op::Subtract(a, b) => {
            check_filter_predicate(*a, predicate) || check_filter_predicate(*b, predicate)
        }
        Op::Exclude(filter)
        | Op::Select(filter)
        | Op::Pin(filter)
        | Op::TreeId(_, filter)
        | Op::Meta(_, filter)
        | Op::Unapply(_, filter)
        | Op::Starlark(_, filter) => check_filter_predicate(*filter, predicate),
        _ => false,
    }
}

fn needs_repository_resolution(filter: Filter) -> bool {
    check_filter_predicate(filter, &|op| {
        matches!(
            op,
            Op::Workspace(_) | Op::Stored(_) | Op::Starlark(_, _) | Op::Rev(_) | Op::Hook(_)
        )
    })
}

struct RepositoryFilterResolver<'a> {
    transaction: &'a cache::Transaction,
    odb: &'a josh_memodb::Odb,
    input: Rewrite,
    parser: &'a dyn Fn(&str) -> anyhow::Result<Filter>,
    parsed_blobs: HashMap<gix_hash::ObjectId, Filter>,
    resolved: HashMap<(Filter, gix_hash::ObjectId), Option<Filter>>,
}

impl RepositoryFilterResolver<'_> {
    fn parsed_definition(
        &mut self,
        reader: &tree::TreeReader,
        path: &Path,
    ) -> anyhow::Result<Filter> {
        let path = normalize_path(path);
        let Some(entry) = tree::get_path_entry_at(self.transaction, self.odb, reader, &path)?
        else {
            return Ok(Filter::new().empty());
        };
        let parsed = if let Some(filter) = self.parsed_blobs.get(&entry.oid) {
            *filter
        } else {
            let bytes = tree::blob_bytes(self.odb, entry.oid)
                .ok_or_else(|| anyhow!("definition `{}` is not a readable blob", path.display()))?;
            anyhow::ensure!(
                !bytes.contains(&0),
                "definition `{}` contains NUL bytes",
                path.display()
            );
            let text = std::str::from_utf8(&bytes)
                .with_context(|| format!("definition `{}` is not UTF-8", path.display()))?;
            let filter = (self.parser)(text)
                .with_context(|| format!("failed to parse definition `{}`", path.display()))?;
            self.parsed_blobs.insert(entry.oid, filter);
            filter
        };
        Ok(parsed)
    }

    fn definition(
        &mut self,
        tree_id: gix_hash::ObjectId,
        reader: &tree::TreeReader,
        path: &Path,
    ) -> anyhow::Result<Filter> {
        let parsed = self.parsed_definition(reader, path)?;
        let filter = self.resolve(parsed, tree_id, reader).with_context(|| {
            format!(
                "failed to resolve definition `{}` in tree {tree_id}",
                path.display()
            )
        })?;
        invert(filter).with_context(|| {
            format!(
                "definition `{}` in tree {tree_id} is not invertible",
                path.display()
            )
        })?;
        Ok(filter)
    }

    fn script(&self, reader: &tree::TreeReader, path: &Path) -> anyhow::Result<String> {
        let path = normalize_path(path);
        let entry = tree::get_path_entry_at(self.transaction, self.odb, reader, &path)?
            .ok_or_else(|| anyhow!("definition `{}` does not exist", path.display()))?;
        let bytes = tree::blob_bytes(self.odb, entry.oid)
            .ok_or_else(|| anyhow!("definition `{}` is not a readable blob", path.display()))?;
        anyhow::ensure!(
            !bytes.contains(&0),
            "definition `{}` contains NUL bytes",
            path.display()
        );
        Ok(std::str::from_utf8(&bytes)
            .with_context(|| format!("definition `{}` is not UTF-8", path.display()))?
            .to_owned())
    }

    fn resolve(
        &mut self,
        filter: Filter,
        tree_id: gix_hash::ObjectId,
        reader: &tree::TreeReader,
    ) -> anyhow::Result<Filter> {
        if !needs_repository_resolution(filter) {
            return Ok(filter);
        }
        if let Some(cached) = self.resolved.get(&(filter, tree_id)) {
            return Ok(cached.unwrap_or_else(|| Filter::new().empty()));
        }
        self.resolved.insert((filter, tree_id), None);

        let resolved = match to_op(filter) {
            Op::Compose(filters) => {
                let filters = filters
                    .into_iter()
                    .map(|filter| self.resolve(filter, tree_id, reader))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                to_filter(Op::Compose(filters))
            }
            Op::Chain(filters) => {
                let mut result = Vec::with_capacity(filters.len());
                let mut current_tree = tree_id;
                for (index, filter) in filters.iter().copied().enumerate() {
                    let current_reader;
                    let reader = if current_tree == tree_id {
                        reader
                    } else {
                        current_reader = tree::read_tree(self.transaction, self.odb, current_tree)?;
                        &current_reader
                    };
                    let filter = self.resolve(filter, current_tree, reader)?;
                    result.push(filter);
                    if filters[index + 1..]
                        .iter()
                        .copied()
                        .any(needs_repository_resolution)
                    {
                        current_tree = apply(
                            self.transaction,
                            filter,
                            self.input.clone().with_tree(current_tree),
                        )
                        .context("failed to apply repository-filter chain prefix")?
                        .tree_id();
                    }
                }
                to_filter(Op::Chain(result))
            }
            op @ (Op::Rev(_) | Op::Hook(_)) => {
                let selected = resolve_commit_filter(self.transaction, &op, self.input.commit)?;
                self.resolve(selected, tree_id, reader)?
            }
            Op::Subtract(a, b) => to_filter(Op::Subtract(
                self.resolve(a, tree_id, reader)?,
                self.resolve(b, tree_id, reader)?,
            )),
            Op::Exclude(filter) => to_filter(Op::Exclude(self.resolve(filter, tree_id, reader)?)),
            Op::Select(filter) => to_filter(Op::Select(self.resolve(filter, tree_id, reader)?)),
            Op::Meta(meta, filter) => {
                to_filter(Op::Meta(meta, self.resolve(filter, tree_id, reader)?))
            }
            Op::Pin(filter) => to_filter(Op::Pin(self.resolve(filter, tree_id, reader)?)),
            Op::TreeId(path, filter) => {
                to_filter(Op::TreeId(path, self.resolve(filter, tree_id, reader)?))
            }
            Op::Unapply(commit, filter) => {
                to_filter(Op::Unapply(commit, self.resolve(filter, tree_id, reader)?))
            }
            Op::Stored(path) => {
                let definition_path = path.with_added_extension("josh");
                let definition = self.definition(tree_id, reader, &definition_path)?;
                compose(&[Filter::new().file(definition_path), definition])
            }
            Op::Workspace(path) => {
                let definition_path = path.join("workspace.josh");
                let parsed = self.parsed_definition(reader, &definition_path)?;
                if let Op::Workspace(redirect_path) = peel_op(parsed) {
                    let redirect =
                        to_filter(Op::Exclude(Filter::new().file(&path))).chain(parsed.peel());
                    self.resolve(
                        propagate_meta(redirect, &parsed.into_meta()),
                        tree_id,
                        reader,
                    )
                    .with_context(|| {
                        format!(
                            "failed to resolve workspace redirect `{}` to `{}` in tree {tree_id}",
                            path.display(),
                            redirect_path.display()
                        )
                    })?
                } else {
                    let parsed = self.definition(tree_id, reader, &definition_path)?;
                    let base = to_filter(Op::Subdir(path));
                    compose(&[
                        base.chain(Filter::new().file("workspace.josh")),
                        compose(&[parsed, base]),
                    ])
                }
            }
            Op::Starlark(path, subfilter) => {
                check_experimental_features_enabled("Starlark filter")?;
                let subfilter = self.resolve(subfilter, tree_id, reader)?;
                let filtered_tree = apply(
                    self.transaction,
                    subfilter,
                    self.input.clone().with_tree(tree_id),
                )
                .with_context(|| {
                    format!(
                        "failed to apply Starlark input filter `{}` in tree {tree_id}",
                        path.display()
                    )
                })?
                .tree_id();
                let script_path = path.with_added_extension("star");
                let script = self.script(reader, &script_path)?;
                let generated = josh_starlark::evaluate(&script, filtered_tree, self.odb)
                    .with_context(|| {
                        format!(
                            "failed to evaluate Starlark definition `{}` in tree {tree_id}",
                            script_path.display()
                        )
                    })?;
                let generated = self.resolve(generated, tree_id, reader)?;
                let resolved = compose(&[
                    Filter::new().file(script_path.clone()),
                    subfilter,
                    generated,
                ]);
                invert(resolved).with_context(|| {
                    format!(
                        "Starlark definition `{}` in tree {tree_id} is not invertible",
                        script_path.display()
                    )
                })?;
                resolved
            }
            _ => filter,
        };

        self.resolved.insert((filter, tree_id), Some(resolved));
        Ok(resolved)
    }
}

/// Resolve a virtual definition against an original input commit.
///
/// The caller-supplied parser resolves object expressions. Revision branches and hooks
/// select against `input_commit`, while nested definitions are read from intermediate
/// chain trees. The returned filter contains no `Stored`, `Workspace`, `Starlark`,
/// `Rev`, or `Hook` operations and can be applied after squashing the input.
///
/// Unlike a stored file, the virtual definition adds no source file and does not
/// require the outer filter to be invertible. Nested stored definitions retain their
/// invertibility checks. Resolution errors propagate with definition context, and
/// caches are local to this call.
pub fn resolve_repository_filters(
    transaction: &cache::Transaction,
    filter: Filter,
    input_commit: gix_hash::ObjectId,
    parser: &dyn Fn(&str) -> anyhow::Result<Filter>,
) -> anyhow::Result<Filter> {
    let odb = transaction.odb();
    let commit = objects::CommitData::read(odb, input_commit)?;
    let input = Rewrite::from_commit_data(&commit)?;
    let tree_id = input.tree_id();
    let reader = tree::read_tree(transaction, odb, tree_id)?;
    RepositoryFilterResolver {
        transaction,
        odb,
        input,
        parser,
        parsed_blobs: HashMap::new(),
        resolved: HashMap::new(),
    }
    .resolve(filter, tree_id, &reader)
}

fn get_rev_filter(
    transaction: &cache::Transaction,
    commit_id: gix_hash::ObjectId,
    filters: &[(RevMatch, Filter)],
) -> anyhow::Result<Filter> {
    // First match wins - iterate in order
    for (match_op, startfilter) in filters {
        let filter_tip = match *match_op {
            RevMatch::AncestorStrict(oid)
            | RevMatch::AncestorInclusive(oid)
            | RevMatch::Equal(oid) => Some(oid),
            RevMatch::Default => None,
        };
        if let Some(filter_tip) = filter_tip
            && !transaction.odb().contains(filter_tip)
        {
            return Err(anyhow!("`:rev(...)` with nonexistent OID: {}", filter_tip));
        }
        let matches = match *match_op {
            RevMatch::AncestorStrict(filter_tip) => {
                is_ancestor_of(transaction, commit_id, filter_tip)? && commit_id != filter_tip
            }
            RevMatch::AncestorInclusive(filter_tip) => {
                is_ancestor_of(transaction, commit_id, filter_tip)?
            }
            RevMatch::Equal(filter_tip) => commit_id == filter_tip,
            RevMatch::Default => true,
        };

        if matches {
            return Ok(*startfilter);
        }
    }

    // No match found, return Nop
    Ok(to_filter(Op::Nop))
}

pub fn apply_to_commit2(
    filter: Filter,
    commit_id: gix_hash::ObjectId,
    transaction: &cache::Transaction,
) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    match apply_to_commit_inner(filter, commit_id, transaction) {
        Err(error) if is_unresolved_revision(&error) => {
            if let Some(filtered) = transaction.get(filter, commit_id)? {
                return Ok(Some(filtered));
            }
            let commit = objects::CommitData::read(transaction.odb(), commit_id)?;
            let parents = commit
                .parent_ids()
                .map(|parent| transaction.get(filter, parent))
                .collect::<anyhow::Result<Option<Vec<_>>>>()?;
            let parents = some_or!(parents, { return Ok(None) });
            Some(history::create_filtered_commit(
                &commit,
                parents,
                Rewrite::from_commit_data(&commit)?.with_tree(tree::empty_id()),
                transaction,
                filter,
            ))
            .transpose()
        }
        result => result,
    }
}

fn apply_to_commit_inner(
    filter: Filter,
    commit_id: gix_hash::ObjectId,
    transaction: &cache::Transaction,
) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    let op = peel_op(filter);
    let contextual = check_filter_predicate(filter, &|op| {
        matches!(
            op,
            Op::Workspace(_) | Op::Stored(_) | Op::Starlark(_, _) | Op::Rev(_) | Op::Hook(_)
        )
    });

    if filter == Filter::new() {
        return Ok(Some(commit_id));
    }

    // First match: oid-only fast paths, no object loads. The commit bytes are only read
    // after the memo gate below, so memo hits stay zero-I/O.
    match &op {
        Op::Empty => return Ok(Some(gix_hash::ObjectId::null(gix_hash::Kind::Sha1))),

        Op::Chain(_) => {
            let mut current_oid = commit_id;
            for f in flatten_chain(filter) {
                if current_oid == gix_hash::ObjectId::null(gix_hash::Kind::Sha1) {
                    break;
                }
                let r = some_or!(apply_to_commit_inner(f, current_oid, transaction)?, {
                    return Ok(None);
                });
                current_oid = r;
            }
            transaction.insert(filter, commit_id, current_oid, false)?;
            return Ok(Some(current_oid));
        }
        Op::Squash => {
            let odb = transaction.odb();
            let commit = objects::CommitData::read(odb, commit_id)?;
            odb.read_header(commit.tree_id()?)?;
            return Some(history::rewrite_commit(
                odb,
                &commit,
                &[],
                Rewrite::from_commit_data(&commit)?,
                history::GpgsigMode::Remove,
            ))
            .transpose();
        }
        Op::Downstack(base) => {
            if let Some(oid) = transaction.get(filter, commit_id)? {
                return Ok(Some(oid));
            }
            let new_oid = downstack(transaction, commit_id, base.to_owned())?;
            transaction.insert(filter, commit_id, new_oid, false)?;
            return Ok(Some(new_oid));
        }
        _ if !contextual => {
            if let Some(oid) = transaction.get(filter, commit_id)? {
                return Ok(Some(oid));
            }
        }
        _ => {}
    };

    let odb = transaction.odb();
    let commit = objects::CommitData::read(odb, commit_id)?;
    // Validate the commit's tree before any filter work (a header probe: no decompression,
    // no parse). Without this gate, an apply over a partially unreadable input can buffer
    // fresh objects into the store before a later read aborts the walk, and the partial
    // write would change the next flush's pack.
    odb.read_header(commit.tree_id()?)?;

    if contextual {
        let resolve = |input: &objects::CommitData| {
            let tree = input.tree_id()?;
            let reader = tree::read_tree(transaction, odb, tree)?;
            legalize_stored(transaction, odb, filter, tree, Some(input.id()), &reader)
        };
        // Resolve before looking up the commit cache: a cached empty whole view must still
        // propagate failure when this filter is later used as one step of a larger view.
        let commit_filter = resolve(&commit)?;
        if let Some(oid) = transaction.get(filter, commit_id)? {
            return Ok(Some(oid));
        }
        let parent_filters = commit
            .parent_ids()
            .map(|parent| {
                let input = objects::CommitData::read(odb, parent)?;
                let resolved = match resolve(&input) {
                    Err(error) if is_unresolved_revision(&error) => to_filter(Op::Empty),
                    result => result?,
                };
                Ok((parent, resolved))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        return per_rev_filter(transaction, &commit, filter, commit_filter, parent_filters);
    }

    let rewrite_data = match &op {
        Op::Prune => {
            let p: Vec<_> = commit.parent_ids().collect();

            if p.len() > 1 {
                let parent = some_or!(transaction.get(filter, p[0])?, {
                    return Ok(None);
                });

                let parent_tree = history::filtered_parent_tree_id(transaction, parent)?;

                if parent_tree == commit.tree_id()? {
                    return Ok(Some(history::drop_commit(
                        commit.id(),
                        vec![parent],
                        transaction,
                        filter,
                    )?));
                }
            }

            Rewrite::from_commit_data(&commit)?
        }
        Op::Export => {
            check_experimental_features_enabled("export filter")?;
            let filtered_parent_ids = {
                commit
                    .parent_ids()
                    .map(|x| transaction.get(filter, x))
                    .collect::<anyhow::Result<Option<_>>>()?
            };

            let filtered_parent_ids: Vec<gix_hash::ObjectId> =
                some_or!(filtered_parent_ids, { return Ok(None) });

            let rewrite_data = apply(transaction, filter, Rewrite::from_commit_data(&commit)?)?;
            // A pointer-update splice has a referenced-history parent with the
            // exported tree that descends from the normal first parent. Drop
            // that splice here instead of pruning every trivial merge.
            let inferred_parent = if let Some(first_parent) = filtered_parent_ids.first() {
                let mut inferred_parent = None;
                for parent in filtered_parent_ids.iter().skip(1) {
                    if history::filtered_parent_tree_id(transaction, *parent)?
                        == rewrite_data.tree_id()
                        && objects::is_descendant_of(transaction.odb(), *parent, *first_parent)?
                    {
                        inferred_parent = Some(*parent);
                        break;
                    }
                }
                inferred_parent
            } else {
                None
            };

            if let Some(parent) = inferred_parent {
                return Some(history::drop_commit(
                    commit.id(),
                    vec![parent],
                    transaction,
                    filter,
                ))
                .transpose();
            }

            return Some(history::create_filtered_commit(
                &commit,
                filtered_parent_ids,
                rewrite_data,
                transaction,
                filter,
            ))
            .transpose();
        }
        Op::Fold => {
            let filtered_parent_ids = commit
                .parent_ids()
                .map(|x| transaction.get(filter, x))
                .collect::<anyhow::Result<Option<Vec<_>>>>()?;

            let filtered_parent_ids = some_or!(filtered_parent_ids, { return Ok(None) });

            let trees: Vec<gix_hash::ObjectId> = filtered_parent_ids
                .iter()
                .map(|x| history::filtered_parent_tree_id(transaction, *x))
                .collect::<anyhow::Result<_>>()?;

            let mut filtered_tree = commit.tree_id()?;

            for t in trees {
                filtered_tree = tree::overlay(transaction, filtered_tree, t)?;
            }

            Rewrite::from_commit_data(&commit)?.with_tree(filtered_tree)
        }
        Op::Unapply(..) => apply(transaction, filter, Rewrite::from_commit_data(&commit)?)?,

        _ => apply(transaction, filter, Rewrite::from_commit_data(&commit)?)?,
    };

    let tree_data = rewrite_data;

    let filtered_parent_ids = {
        commit
            .parent_ids()
            .map(|x| transaction.get(filter, x))
            .collect::<anyhow::Result<Option<Vec<gix_hash::ObjectId>>>>()?
    };

    let mut filtered_parent_ids = some_or!(filtered_parent_ids, { return Ok(None) });
    let normal_parent_count = filtered_parent_ids.len();
    let original_target = filtered_parent_ids
        .first()
        .copied()
        .unwrap_or_else(|| gix_hash::ObjectId::null(gix_hash::Kind::Sha1));
    if !object_deref::append_parents(
        transaction,
        &commit,
        filter,
        commit.first_parent_id().map(|_| filter),
        tree_data.tree_id(),
        original_target,
        &mut filtered_parent_ids,
    )? {
        return Ok(None);
    }

    let filtered_commit = if filtered_parent_ids.len() > normal_parent_count {
        history::create_filtered_commit_with_forced_parents(
            &commit,
            filtered_parent_ids,
            tree_data,
            transaction,
            filter,
            filter.into_meta(),
        )
    } else {
        history::create_filtered_commit(
            &commit,
            filtered_parent_ids,
            tree_data,
            transaction,
            filter,
        )
    };
    Some(filtered_commit).transpose()
}

/// Filter a single tree. This does not involve walking history and is thus fast in most cases.
pub fn apply(
    transaction: &cache::Transaction,
    filter: Filter,
    x: Rewrite,
) -> anyhow::Result<Rewrite> {
    // One facade handle for the whole (possibly deeply recursive) application -- building it
    // per recursion level would cost an FFI round-trip each.
    let odb = transaction.odb();
    apply_impl(transaction, odb, filter, x)
}

fn apply_impl(
    transaction: &cache::Transaction,
    odb: &josh_memodb::Odb,
    filter: Filter,
    x: Rewrite,
) -> anyhow::Result<Rewrite> {
    let op = peel_op(filter);
    match &op {
        Op::Nop => Ok(x),
        Op::Empty => Ok(x.with_tree(tree::empty_id())),
        Op::Fold => Ok(x),
        Op::Squash => Ok(x),
        Op::Author(author, email) => {
            Ok(x.with_author((author.clone().into(), email.clone().into())))
        }
        Op::Committer(author, email) => {
            Ok(x.with_committer((author.clone().into(), email.clone().into())))
        }
        Op::Message(m, r) => {
            // Rewriting a message leaves the tree alone, so with neither a commit nor a
            // message to transform this is identity, like the other history-only filters.
            if x.commit == gix_hash::ObjectId::null(gix_hash::Kind::Sha1) && x.message.is_none() {
                return Ok(x);
            }

            let tree = x.tree_id();
            let tree_id = tree.to_string();
            let commit = x.commit;
            let commit_id = commit.to_string();

            // The template is the one consumer that needs the message as text, so the UTF-8
            // decode happens here, and only here. A commit that cannot be read or parsed is
            // an error rather than an empty message.
            let message = if let Some(ref m) = x.message {
                std::str::from_utf8(m.as_ref())?.to_string()
            } else {
                let base = objects::CommitData::read(odb, commit)?;
                std::str::from_utf8(base.message_raw()?)?.to_string()
            };

            // One lazily-read tree shared by all template keys: a key-less template reads
            // nothing, and an unreadable tree keeps the keys' tolerance ("" / zero oid).
            let tree_reader = std::cell::OnceCell::new();
            let reader = || {
                tree_reader
                    .get_or_init(|| tree::read_tree(transaction, odb, tree).ok())
                    .as_ref()
            };

            Ok(x.with_message(
                text::transform_with_template(r, m, &message, |key: &str| -> Option<String> {
                    match key {
                        "#" => Some(tree_id.clone()),
                        "@" => Some(commit_id.clone()),
                        key if key.starts_with("/") => Some(
                            reader()
                                .map(|p| {
                                    tree::get_blob_at(
                                        transaction,
                                        odb,
                                        p,
                                        std::path::Path::new(&key[1..]),
                                    )
                                })
                                .unwrap_or_default(),
                        ),

                        key if key.starts_with("#") => Some(
                            reader()
                                .and_then(|p| {
                                    tree::get_path_entry_at(
                                        transaction,
                                        odb,
                                        p,
                                        std::path::Path::new(&key[1..]),
                                    )
                                    .ok()
                                    .flatten()
                                })
                                .map(|e| e.oid)
                                .unwrap_or(gix_hash::ObjectId::null(gix_hash::Kind::Sha1))
                                .to_string(),
                        ),
                        _ => None,
                    }
                })?
                .into(),
            ))
        }
        Op::Prune | Op::Export => Ok(x),
        Op::Rev(_) => Err(anyhow!("not applicable to tree: rev")),
        Op::RegexReplace(replacements) => {
            let mut t = x.tree_id();
            for (regex, replacement) in replacements {
                t = tree::regex_replace(t, regex, replacement, transaction)?;
            }
            Ok(x.with_tree(t))
        }

        Op::Pattern(cp) => {
            let input = x.tree_id();
            let key = peel_filter(filter).id();
            let t = if cp.fallback {
                // More components than the NFA state mask can hold: match full paths.
                tree::remove_pred(
                    transaction,
                    &mut String::new(),
                    input,
                    &|path, isblob| {
                        isblob && cp.full.matches_with(path, tree::PATTERN_MATCH_OPTIONS)
                    },
                    key,
                )?
            } else {
                tree::remove_pattern(
                    transaction,
                    input,
                    cp,
                    key,
                    tree::CompiledPattern::initial_state(),
                )?
            };
            Ok(if t == input { x } else { x.with_tree(t) })
        }
        Op::Insert(dest_path, content) => {
            let (oid, mode, is_tree) = match content {
                InsertContent::Inline(s) => (
                    odb.write(gix_object::Kind::Blob, s.as_bytes()),
                    0o100644,
                    false,
                ),
                // The kind comes from the header alone; a missing oid folds into the
                // "neither" arm below.
                InsertContent::Oid(oid) => match odb.try_kind(*oid) {
                    Ok(Some(gix_object::Kind::Blob)) => (oid.to_owned(), 0o100644, false),
                    Ok(Some(gix_object::Kind::Tree)) => (oid.to_owned(), 0o040000, true),
                    _ => {
                        return Err(anyhow::anyhow!(
                            "insert: {} is neither a blob nor a tree",
                            oid
                        ));
                    }
                },
            };
            // `:$.=<oid>` replaces the whole output tree with the referenced object. Only a
            // tree is valid at the root; a blob there is rejected (it would otherwise be
            // silently dropped, since git trees cannot have a blob at their root).
            if dest_path.as_path() == std::path::Path::new(".") {
                if is_tree {
                    return Ok(x.with_tree(oid));
                }
                return Err(anyhow::anyhow!(
                    "insert: `:$.=<oid>` requires a tree; a blob cannot be placed at the tree root"
                ));
            }
            Ok(x.with_tree(tree::insert_oid(
                odb,
                tree::empty_id(),
                dest_path,
                oid,
                mode,
            )?))
        }
        Op::File(dest_path, source_path) => {
            // The source entry's raw mode is carried into the copy, like every other kept
            // entry; lookup failures fold into the fallback.
            let (file, mode) =
                match tree::get_path_entry(transaction, odb, x.tree_id(), source_path) {
                    Ok(Some(e)) => (e.oid, e.mode.value() as i32),
                    _ => (gix_hash::ObjectId::null(gix_hash::Kind::Sha1), 0o100644),
                };
            Ok(x.with_tree(tree::insert_oid(
                odb,
                tree::empty_id(),
                dest_path,
                file,
                mode,
            )?))
        }

        Op::Subdir(path) => {
            // A missing path, a non-tree entry (e.g. a blob), or a failed lookup has no
            // subtree.
            let subtree = match tree::get_path_entry(transaction, odb, x.tree_id(), path) {
                Ok(Some(entry)) if entry.mode.is_tree() => entry.oid,
                _ => tree::empty_id(),
            };
            Ok(x.with_tree(subtree))
        }
        Op::Prefix(path) => {
            let tree = x.tree_id();
            Ok(x.with_tree(tree::insert_oid(
                odb,
                tree::empty_id(),
                path,
                tree,
                0o040000,
            )?))
        }

        Op::Subtract(a, b) => {
            let af = apply_impl(transaction, odb, *a, x.clone())?;
            let bf = apply_impl(transaction, odb, *b, x.clone())?;
            let bu = apply_impl(transaction, odb, invert(*b)?, bf)?;
            let ba = apply_impl(transaction, odb, *a, bu)?.tree_id();
            Ok(x.with_tree(tree::subtract(transaction, af.tree_id(), ba)?))
        }
        Op::Exclude(b) => {
            let bf = apply_impl(transaction, odb, *b, x.clone())?.tree_id();
            let tree = x.tree_id();
            Ok(x.with_tree(tree::subtract(transaction, tree, bf)?))
        }
        Op::Select(b) => {
            let bf = apply_impl(transaction, odb, *b, x.clone())?.tree_id();
            let inside = tree::intersect(transaction, x.tree_id(), bf)?;
            Ok(x.with_tree(inside))
        }

        Op::Paths => {
            let tree = x.tree_id();
            Ok(x.with_tree(tree::pathstree("", tree, transaction)?))
        }
        Op::Index => {
            let index_cache = transaction.trigram_index_cache(x.commit);
            let tree = x.tree_id();
            Ok(x.with_tree(josh_search::trigram_index(
                odb,
                &index_cache,
                &mut transaction.trigram_indexer(),
                tree,
            )?))
        }

        Op::Invert => {
            let tree = x.tree_id();
            Ok(x.with_tree(tree::invert_paths(transaction, odb, "", tree)?))
        }

        Op::Workspace(path) => {
            // An unreadable or unparseable input tree is a hard error (the get_* helpers
            // below would fold it to Op::Empty), and every probe shares the one parse.
            let tree = x.tree_id();
            let tree_reader = tree::read_tree(transaction, odb, tree)?;
            let input_commit =
                (x.commit != gix_hash::ObjectId::null(gix_hash::Kind::Sha1)).then_some(x.commit);
            let f = get_workspace(transaction, odb, tree, input_commit, &tree_reader, path)?;
            apply_impl(transaction, odb, f, x)
        }
        Op::Stored(path) => {
            let tree = x.tree_id();
            let tree_reader = tree::read_tree(transaction, odb, tree)?;
            let input_commit =
                (x.commit != gix_hash::ObjectId::null(gix_hash::Kind::Sha1)).then_some(x.commit);
            let f = get_stored(transaction, odb, tree, input_commit, &tree_reader, path)?;
            apply_impl(transaction, odb, f, x)
        }
        Op::Starlark(path, subfilter) => {
            let tree = x.tree_id();
            let tree_reader = tree::read_tree(transaction, odb, tree)?;
            let input_commit = (!x.commit.is_null()).then_some(x.commit);
            let subfilter = legalize_stored(
                transaction,
                odb,
                *subfilter,
                tree,
                input_commit,
                &tree_reader,
            )?;
            let f = get_starlark(
                transaction,
                odb,
                tree,
                input_commit,
                &tree_reader,
                path,
                subfilter,
            )?;
            apply_impl(transaction, odb, f, x)
        }
        Op::TreeId(path, subfilter) => {
            let tree_oid = apply_impl(transaction, odb, *subfilter, x.clone())?.tree_id();
            Ok(x.with_tree(tree::insert_oid(
                odb,
                tree::empty_id(),
                path,
                tree_oid,
                0o160000,
            )?))
        }
        Op::ObjectRef(path) => {
            if let Ok(Some(entry)) = tree::get_path_entry(transaction, odb, x.tree_id(), path) {
                Ok(x.with_tree(tree::insert_oid(
                    odb,
                    tree::empty_id(),
                    path,
                    entry.oid,
                    0o160000,
                )?))
            } else {
                Ok(x)
            }
        }
        Op::ObjectDeref(path) => {
            // If path doesn't exist in input, do nothing (nop).
            let entry = match tree::get_path_entry(transaction, odb, x.tree_id(), path) {
                Ok(Some(e)) => e,
                _ => return Ok(x),
            };
            if !entry.mode.is_commit() {
                return Err(anyhow::anyhow!(
                    ":#: expected gitlink at path: {}",
                    path.display()
                ));
            }
            let oid = entry.oid;
            // Header lookup can resolve the virtual empty tree; existence checks cannot.
            let (oid, mode) = match odb.try_kind(oid) {
                Ok(Some(gix_object::Kind::Commit)) => (git::read_tree_id(odb, oid)?, 0o040000),
                Ok(Some(gix_object::Kind::Tree)) => (oid, 0o040000),
                Ok(Some(gix_object::Kind::Blob)) => (oid, 0o100644),
                _ => {
                    return Err(anyhow::anyhow!(":#: object not found in repo: {}", oid));
                }
            };
            Ok(x.with_tree(tree::insert_oid(odb, tree::empty_id(), path, oid, mode)?))
        }

        Op::Compose(filters) => {
            let filtered: Vec<_> = filters
                .iter()
                .map(|f| apply_impl(transaction, odb, *f, x.clone()))
                .collect::<anyhow::Result<_>>()?;
            let filtered: Vec<_> = filters
                .iter()
                .zip(filtered.iter().map(|t| t.tree_id()))
                .collect();
            Ok(x.with_tree(tree::compose(transaction, filtered)?))
        }

        Op::Chain(filters) => {
            let mut result = x;
            for filter in filters {
                result = apply_impl(transaction, odb, *filter, result)?;
            }
            Ok(result)
        }
        Op::Hook(_) => Err(anyhow!("not applicable to tree: hook")),

        Op::Unapply(target, uf) => {
            check_experimental_features_enabled("unapply filter")?;
            let target = objects::CommitData::read(odb, target.to_owned())?;
            // The message must parse as an oid, so non-UTF-8 is an error.
            let target_msg = target.message()?;
            let target = gix_hash::ObjectId::from_str(std::str::from_utf8(target_msg)?)?;
            let target_tree = git::read_tree_id(odb, target)?;
            /* dbg!(&uf); */
            Ok(Rewrite::from_tree(filter::unapply(
                transaction,
                *uf,
                x.tree_id(),
                target_tree,
                None,
            )?))
        }
        Op::Pin(_) => Ok(x),
        Op::Downstack(_) => Err(anyhow!("not applicable to tree: downstack")),
        Op::Meta(_, _) => unreachable!(),
    }
}

/// Calculate a tree with minimal differences from `parent_tree`
/// such that `apply(unapply(tree, parent_tree)) == tree`.
///
/// `commits` carries the commit being reconstructed and the specific original parent whose tree is
/// `parent_tree`. It is required to reverse commit-resolved per-commit filters (`:rev` / `:hook`),
/// whose sub-filter is chosen from commit identity rather than the tree; callers that only ever pass
/// tree-reversible filters pass `None`.
pub fn unapply(
    transaction: &cache::Transaction,
    filter: Filter,
    tree: gix_hash::ObjectId,
    parent_tree: gix_hash::ObjectId,
    commits: Option<(gix_hash::ObjectId, gix_hash::ObjectId)>,
) -> anyhow::Result<gix_hash::ObjectId> {
    // A `:rev(...)` filter has no static inverse (`invert` returns `Err`, like `:workspace` /
    // `:stored` / `:starlark`), so this generic path is automatically skipped for it and it falls
    // through to the per-commit handler / chain recursion below.
    if let Ok(inverted) = invert(filter) {
        let filtered = apply(
            transaction,
            invert(inverted)?,
            Rewrite::from_tree(parent_tree),
        )?;
        let matching = apply(transaction, inverted, filtered)?;
        let stripped = tree::subtract(transaction, parent_tree, matching.tree_id())?;
        let x = apply(transaction, inverted, Rewrite::from_tree(tree))?;

        return tree::overlay(transaction, x.tree_id(), stripped);
    }

    // `peel_op` (not `to_op`) so a `:~(...)[...]` meta wrapper around e.g. `:rev(...)` is seen
    // through: the meta options (history flags) only affect the forward direction, and the
    // per-commit reverse handler needs the wrapped operator.
    if let Some(ws) =
        unapply_per_rev_filter(transaction, &peel_op(filter), tree, parent_tree, commits)?
    {
        return Ok(ws);
    }

    if let Op::Chain(filters) = peel_op(filter) {
        // Split into first and rest, unapply recursively
        let (first, rest) = match filters.split_first() {
            Some((first, rest)) => (first, rest),
            None => return Ok(tree),
        };

        if rest.is_empty() {
            return unapply(transaction, *first, tree, parent_tree, commits);
        }

        let rest_chain = to_filter(Op::Chain(rest.to_vec()));

        // Compute filtered_parent_tree for the first filter. `:rev`/`:hook` select their sub-filter
        // from commit identity rather than the tree, so they cannot be applied at tree level:
        // resolve the parent's concrete sub-filter and apply that instead. Without commit context
        // (tree-only callers) it is unresolvable, so this is an error rather than a silent identity.
        let first_op = peel_op(*first);
        let filtered_parent_tree = if is_commit_resolved_filter(&first_op) {
            let (_, parent) = commits.ok_or_else(|| {
                anyhow!(
                    "cannot reverse a per-commit filter (`:rev`/`:hook`) without commit context"
                )
            })?;
            let parent_filter = resolve_commit_filter(transaction, &first_op, parent)?;
            apply(transaction, parent_filter, Rewrite::from_tree(parent_tree))?.tree_id()
        } else {
            let first_normalized = if let Ok(first_inverted) = invert(*first) {
                invert(first_inverted)?
            } else {
                *first
            };
            apply(
                transaction,
                first_normalized,
                Rewrite::from_tree(parent_tree),
            )?
            .tree_id()
        };

        // Recursively unapply: first unapply the rest, then unapply first
        return unapply(
            transaction,
            *first,
            unapply(transaction, rest_chain, tree, filtered_parent_tree, commits)?,
            parent_tree,
            commits,
        );
    }

    Err(anyhow!("filter cannot be unapplied"))
}

/// Reverse a per-commit filter (`:workspace` / `:stored` / `:starlark` / `:rev` / `:hook`), whose
/// concrete sub-filter differs between the commit being reconstructed and its parent. `filter` is
/// the sub-filter resolved for the commit, `original_filter` the one resolved for the specific
/// parent whose tree is `parent_tree`. The reconstruction reproduces the out-of-filter content of
/// `parent_tree` (strip) and overlays the reconstructed in-filter content of `tree`.
fn reverse_strip_overlay(
    transaction: &cache::Transaction,
    filter: Filter,
    original_filter: Filter,
    tree: gix_hash::ObjectId,
    parent_tree: gix_hash::ObjectId,
) -> anyhow::Result<gix_hash::ObjectId> {
    let filtered = apply(
        transaction,
        original_filter,
        Rewrite::from_tree(parent_tree),
    )?;
    let matching = apply(transaction, invert(original_filter)?, filtered)?;
    let stripped = tree::subtract(transaction, parent_tree, matching.tree_id())?;
    let x = apply(transaction, invert(filter)?, Rewrite::from_tree(tree))?;

    tree::overlay(transaction, x.tree_id(), stripped)
}

/// Resolve the concrete sub-filter of a per-commit filter whose selector lives in *commit identity*
/// rather than the tree: `:rev(...)` (commit ancestry) and `:hook` (hook lookup). These mirror the
/// forward `Op::Rev`/`Op::Hook` paths and, unlike `:workspace`/`:stored`/`:starlark`, cannot be
/// resolved from a tree. Returns `Err` for any other op (callers only reach it for rev/hook).
fn resolve_commit_filter(
    transaction: &cache::Transaction,
    op: &Op,
    commit: gix_hash::ObjectId,
) -> anyhow::Result<Filter> {
    match op {
        Op::Rev(revs) => get_rev_filter(transaction, commit, revs),
        Op::Hook(hook) => transaction.lookup_filter_hook(hook, commit),
        _ => Err(anyhow!("not a per-commit (rev/hook) filter")),
    }
}

/// Whether `op` is a per-commit filter whose selector lives in commit identity (`:rev` / `:hook`),
/// so reversing it requires commit context and it cannot be applied at tree level.
fn is_commit_resolved_filter(op: &Op) -> bool {
    matches!(op, Op::Rev(_) | Op::Hook(_))
}

fn unapply_per_rev_filter(
    transaction: &cache::Transaction,
    op: &Op,
    tree: gix_hash::ObjectId,
    parent_tree: gix_hash::ObjectId,
    commits: Option<(gix_hash::ObjectId, gix_hash::ObjectId)>,
) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    if is_commit_resolved_filter(op) {
        // `:rev`/`:hook` select their sub-filter from commit identity (mirroring the forward
        // `Op::Rev`/`Op::Hook` paths): resolve it for the commit being reconstructed and for the
        // specific parent whose tree is `parent_tree`. Unlike the tree-resolved per-commit filters
        // below, this cannot be read from a tree, so without commit context it is an error rather
        // than a silent identity.
        let (commit, parent) = commits.ok_or_else(|| {
            anyhow!("cannot reverse a per-commit filter (`:rev`/`:hook`) without commit context")
        })?;
        let filter = resolve_commit_filter(transaction, op, commit)?;
        let original_filter = resolve_commit_filter(transaction, op, parent)?;
        return Ok(Some(reverse_strip_overlay(
            transaction,
            filter,
            original_filter,
            tree,
            parent_tree,
        )?));
    }
    let parent_commit = commits.map(|(_, parent)| parent);

    match op {
        Op::Workspace(path) => {
            let odb = transaction.odb();
            let tree_reader = tree::read_tree(transaction, odb, tree)?;
            let ws_file =
                tree::get_blob_at(transaction, odb, &tree_reader, Path::new("workspace.josh"));
            let parsed = if let Some(parent_commit) = parent_commit {
                let resolver = RevisionObjectResolver::new(transaction, parent_commit);
                josh_filter::parse_with_resolver(&ws_file, &resolver)?
            } else {
                parse(&ws_file)?
            };
            let parent_reader = tree::read_tree(transaction, odb, parent_tree)?;
            let workspace = legalize_stored(
                transaction,
                odb,
                parsed,
                parent_tree,
                parent_commit,
                &parent_reader,
            )?;
            if invert(workspace).is_err() {
                return Err(anyhow!("Invalid workspace: not reversible"));
            }
            let original_workspace = get_filter(
                transaction,
                odb,
                parent_tree,
                parent_commit,
                &parent_reader,
                &path.join("workspace.josh"),
            )?;

            let root = to_filter(Op::Subdir(path.to_owned()));
            let wsj_file = to_filter(Op::File(
                Path::new("workspace.josh").to_owned(),
                Path::new("workspace.josh").to_owned(),
            ));
            let wsj_file = root.chain(wsj_file);
            let filter = compose(&[wsj_file, compose(&[workspace, root])]);
            let original_filter = compose(&[wsj_file, compose(&[original_workspace, root])]);
            Ok(Some(reverse_strip_overlay(
                transaction,
                filter,
                original_filter,
                tree,
                parent_tree,
            )?))
        }
        Op::Stored(path) => {
            let odb = transaction.odb();
            let stored_path = path.with_added_extension("josh");
            let tree_reader = tree::read_tree(transaction, odb, tree)?;
            let parent_reader = tree::read_tree(transaction, odb, parent_tree)?;
            let stored = get_filter(
                transaction,
                odb,
                parent_tree,
                parent_commit,
                &tree_reader,
                &stored_path,
            )?;
            let original_stored = get_filter(
                transaction,
                odb,
                parent_tree,
                parent_commit,
                &parent_reader,
                &stored_path,
            )?;

            let sj_file = Filter::new().file(stored_path.clone());
            let filter = compose(&[sj_file, stored]);
            let original_filter = compose(&[sj_file, original_stored]);
            Ok(Some(reverse_strip_overlay(
                transaction,
                filter,
                original_filter,
                tree,
                parent_tree,
            )?))
        }
        Op::Starlark(path, subfilter) => {
            let odb = transaction.odb();
            let tree_reader = tree::read_tree(transaction, odb, tree)?;
            let parent_reader = tree::read_tree(transaction, odb, parent_tree)?;
            let filter = get_starlark(
                transaction,
                odb,
                tree,
                parent_commit,
                &tree_reader,
                path,
                *subfilter,
            )?;
            let original_filter = get_starlark(
                transaction,
                odb,
                parent_tree,
                parent_commit,
                &parent_reader,
                path,
                *subfilter,
            )?;
            Ok(Some(reverse_strip_overlay(
                transaction,
                filter,
                original_filter,
                tree,
                parent_tree,
            )?))
        }
        _ => Ok(None),
    }
}

/// Compute warnings for a filter applied to `tree`.
///
/// When `input_commit` is provided, stored and workspace filters may resolve input-relative
/// revision object expressions against that commit. Without commit context, their contents are
/// parsed context-free.
pub fn compute_warnings(
    transaction: &cache::Transaction,
    filter: Filter,
    tree: gix_hash::ObjectId,
    input_commit: Option<gix_hash::ObjectId>,
) -> Vec<String> {
    if let Some(warning) = compute_revision_warning(transaction, filter, tree, input_commit) {
        return vec![warning];
    }
    let mut warnings = Vec::new();
    let mut filter = filter;

    let odb = transaction.odb();
    let parse_filter = |spec: &str| {
        if let Some(input_commit) = input_commit {
            let resolver = RevisionObjectResolver::new(transaction, input_commit);
            josh_filter::parse_with_resolver(spec, &resolver)
        } else {
            parse(spec)
        }
    };

    if let Op::Workspace(path) = to_op(filter) {
        let workspace_filter = &tree::get_blob(
            transaction,
            odb,
            tree,
            &path.join(Path::new("workspace.josh")),
        );
        if let Ok(res) = parse_filter(workspace_filter) {
            filter = res;
        } else {
            warnings.push("couldn't parse workspace\n".to_string());
            return warnings;
        }
    }

    if let Op::Stored(path) = to_op(filter) {
        let stored_path = path.with_added_extension("josh");
        let stored_filter = &tree::get_blob(transaction, odb, tree, &stored_path);
        if let Ok(res) = parse_filter(stored_filter) {
            filter = res;
        } else {
            warnings.push("couldn't parse stored\n".to_string());
            return warnings;
        }
    }

    let filter = opt::flatten(filter);
    if let Op::Compose(filters) = to_op(filter) {
        for f in filters {
            warnings.append(&mut compute_warnings2(transaction, f, tree));
        }
    } else {
        warnings.append(&mut compute_warnings2(transaction, filter, tree));
    }
    warnings
}

fn compute_warnings2(
    transaction: &cache::Transaction,
    filter: Filter,
    tree: gix_hash::ObjectId,
) -> Vec<String> {
    let mut warnings = Vec::new();

    let x = apply(transaction, filter, Rewrite::from_tree(tree));
    if let Ok(x) = x
        && x.tree_id() == tree::empty_id()
    {
        warnings.push(format!("No match for \"{}\"", pretty(filter, 2)));
    }
    warnings
}

/// Check whether `commit` is an ancestor of `tip`, memoizing the ancestor set because callers
/// commonly test many commits against the same tip.
pub fn is_ancestor_of(
    transaction: &cache::Transaction,
    commit: gix_hash::ObjectId,
    tip: gix_hash::ObjectId,
) -> anyhow::Result<bool> {
    if let Ok(tip_sequence_number) = cache::compute_sequence_number(transaction, tip) {
        if cache::compute_sequence_number(transaction, commit)? > tip_sequence_number {
            return Ok(false);
        }
    }

    if let Some(is_ancestor) = transaction
        .memo()
        .ancestors
        .get_with(&tip, |ancestors| ancestors.contains(&commit))
    {
        return Ok(is_ancestor);
    }

    tracing::trace!("is_ancestor_of tip={tip}");
    let mut todo = vec![tip];
    let mut ancestors = std::collections::HashSet::from_iter(todo.iter().copied());
    while let Some(commit) = todo.pop() {
        for parent in crate::git::read_parent_ids(transaction.odb(), commit)? {
            if ancestors.insert(parent) {
                todo.push(parent);
            }
        }
    }
    let is_ancestor = ancestors.contains(&commit);
    transaction.memo().ancestors.insert(tip, ancestors);
    Ok(is_ancestor)
}

fn legalize_pin<F>(f: Filter, c: &F) -> Filter
where
    F: Fn(Filter) -> Filter,
{
    match to_op(f) {
        Op::Compose(f) => {
            let f = f.into_iter().map(|f| legalize_pin(f, c)).collect();
            to_filter(Op::Compose(f))
        }
        Op::Chain(filters) => to_filter(Op::Chain(
            filters.iter().map(|f| legalize_pin(*f, c)).collect(),
        )),
        Op::Subtract(a, b) => to_filter(Op::Subtract(legalize_pin(a, c), legalize_pin(b, c))),
        Op::Exclude(f) => to_filter(Op::Exclude(legalize_pin(f, c))),
        Op::Select(f) => to_filter(Op::Select(legalize_pin(f, c))),
        Op::Meta(meta, f) => to_filter(Op::Meta(meta, legalize_pin(f, c))),
        Op::Pin(f) => c(f),
        _ => f,
    }
}

fn contains_oid_insert(filter: Filter) -> bool {
    check_filter_predicate(filter, &|op| {
        matches!(op, Op::Insert(_, InsertContent::Oid(_)))
    })
}

fn legalize_selector(
    transaction: &cache::Transaction,
    selector: Filter,
    forward_input: gix_hash::ObjectId,
) -> anyhow::Result<Filter> {
    if !contains_oid_insert(selector) {
        return Ok(selector);
    }

    // An object insertion is generative and therefore has no inverse. Freeze its selected
    // paths while the forward input is available so Exclude/Select remain symmetric on push.

    let selected = apply(transaction, selector, Rewrite::from_tree(forward_input))?.tree_id();
    let mut paths = Vec::new();
    objects::walk_tree_preorder(transaction.odb(), selected, &mut |parent, entry| {
        if !entry.mode.is_tree() {
            let name = std::str::from_utf8(entry.filename)?;
            let path = if parent.is_empty() {
                name.into()
            } else {
                Path::new(parent).join(name)
            };
            paths.push(Filter::new().file(path));
        }
        Ok(())
    })?;
    Ok(compose(&paths))
}

fn needs_legalization(f: Filter) -> bool {
    match to_op(f) {
        Op::Insert(_, InsertContent::Oid(_)) => true,
        Op::Stored(_) | Op::Workspace(_) | Op::Starlark(_, _) | Op::Rev(_) | Op::Hook(_) => true,
        Op::Compose(filters) | Op::Chain(filters) => filters.iter().any(|&f| needs_legalization(f)),
        Op::Subtract(a, b) => needs_legalization(a) || needs_legalization(b),
        Op::Exclude(f) | Op::Select(f) | Op::Pin(f) | Op::TreeId(_, f) | Op::Unapply(_, f) => {
            needs_legalization(f)
        }
        Op::Meta(_, f) => needs_legalization(f),
        _ => false,
    }
}

#[derive(Debug)]
struct CachedResolutionError(std::sync::Arc<anyhow::Error>);

impl std::fmt::Display for CachedResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("filter resolution failed")
    }
}

impl std::error::Error for CachedResolutionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}

fn legalize_stored(
    t: &cache::Transaction,
    odb: &josh_memodb::Odb,
    f: Filter,
    tree: gix_hash::ObjectId,
    input_commit: Option<gix_hash::ObjectId>,
    reader: &tree::TreeReader,
) -> anyhow::Result<Filter> {
    if !needs_legalization(f) {
        return Ok(f);
    }

    let cache_key = (f, tree, input_commit);
    if let Some(resolved) = t.memo().legalize.get(&cache_key) {
        return resolved.map_err(|error| anyhow::Error::new(CachedResolutionError(error)));
    }

    // Break recursive cycles with empty output, then replace this with the completed result.
    t.memo()
        .legalize
        .insert(cache_key, Ok(Filter::new().empty()));

    let resolved = (|| -> anyhow::Result<Filter> {
        Ok(match to_op(f) {
            Op::Compose(filters) => to_filter(Op::Compose(
                filters
                    .into_iter()
                    .map(|f| legalize_stored(t, odb, f, tree, input_commit, reader))
                    .collect::<anyhow::Result<Vec<_>>>()?,
            )),
            Op::Chain(filters) => {
                let mut result = Vec::with_capacity(filters.len());
                let mut current_tree = tree;
                for (i, filter) in filters.iter().enumerate() {
                    let legalized = if current_tree == tree {
                        legalize_stored(t, odb, *filter, tree, input_commit, reader)?
                    } else {
                        let current_reader = tree::read_tree(t, odb, current_tree)?;
                        legalize_stored(
                            t,
                            odb,
                            *filter,
                            current_tree,
                            input_commit,
                            &current_reader,
                        )?
                    };
                    result.push(legalized);
                    if filters[i + 1..].iter().any(|&f| needs_legalization(f)) {
                        current_tree = apply(t, legalized, Rewrite::from_tree(current_tree))?.tree;
                    }
                }
                to_filter(Op::Chain(result))
            }
            Op::Subtract(a, b) => to_filter(Op::Subtract(
                legalize_stored(t, odb, a, tree, input_commit, reader)?,
                legalize_stored(t, odb, b, tree, input_commit, reader)?,
            )),
            Op::Exclude(f) => {
                let f = legalize_stored(t, odb, f, tree, input_commit, reader)?;
                to_filter(Op::Exclude(legalize_selector(t, f, tree)?))
            }
            Op::Select(f) => {
                let f = legalize_stored(t, odb, f, tree, input_commit, reader)?;
                to_filter(Op::Select(legalize_selector(t, f, tree)?))
            }
            Op::Meta(meta, f) => to_filter(Op::Meta(
                meta,
                legalize_stored(t, odb, f, tree, input_commit, reader)?,
            )),
            Op::Pin(f) => to_filter(Op::Pin(legalize_stored(
                t,
                odb,
                f,
                tree,
                input_commit,
                reader,
            )?)),
            Op::Stored(path) => get_stored(t, odb, tree, input_commit, reader, &path)?,
            Op::Workspace(path) => {
                if let Some((redirect, _)) = resolve_workspace_redirect(t, odb, reader, &path) {
                    legalize_stored(t, odb, redirect, tree, input_commit, reader)?
                } else {
                    get_workspace(t, odb, tree, input_commit, reader, &path)?
                }
            }
            Op::Starlark(path, sub) => {
                check_experimental_features_enabled("Starlark filter")?;
                get_starlark(
                    t,
                    odb,
                    tree,
                    input_commit,
                    reader,
                    &path,
                    legalize_stored(t, odb, sub, tree, input_commit, reader)?,
                )?
            }
            Op::TreeId(path, f) => to_filter(Op::TreeId(
                path,
                legalize_stored(t, odb, f, tree, input_commit, reader)?,
            )),
            Op::Unapply(commit, f) => to_filter(Op::Unapply(
                commit,
                legalize_stored(t, odb, f, tree, input_commit, reader)?,
            )),
            op @ (Op::Rev(_) | Op::Hook(_)) => {
                let commit = input_commit.context("per-commit filter requires commit context")?;
                let resolved = resolve_commit_filter(t, &op, commit)?;
                legalize_stored(t, odb, resolved, tree, input_commit, reader)?
            }
            _ => f,
        })
    })();

    let resolved = resolved.map_err(|error| match error.downcast::<CachedResolutionError>() {
        Ok(CachedResolutionError(error)) => error,
        Err(error) => std::sync::Arc::new(error),
    });
    t.memo().legalize.insert(cache_key, resolved.clone());
    resolved.map_err(|error| anyhow::Error::new(CachedResolutionError(error)))
}

// Compute the difference between the current commit's filter and each parent's filter.
// Figure out which new entries in this commit's tree appeared because of the filter changes,
// as opposed of the changes of the trees itself. For those entries, we create synthetic
// merges that splice in the history of the new entries coming in. Returns `Ok(None)` to
// propagate the same short-circuit as `apply_to_commit2` (parent not yet filtered).
fn compute_splice_parents(
    transaction: &cache::Transaction,
    commit_filter: Filter,
    parent_filters: Vec<(gix_hash::ObjectId, Filter)>,
    meta: &std::collections::BTreeMap<String, String>,
) -> anyhow::Result<Option<Vec<gix_hash::ObjectId>>> {
    // This is only reached when history splicing is enabled, and `per_rev_filter` rejects `:pin`
    // in that case, so the filters here are pin-free -- no pin handling is needed.
    let splice_parents = parent_filters
        .into_iter()
        .map(|(parent, pcw)| {
            // Collapsing this Subtract as far as possible really matters here: it folds to
            // `Empty` whenever the new filter selects no paths beyond the parent's -- not only
            // for equivalent filters but for any change that does not expand the set, such as a
            // rename or a removal -- and an empty result lets `apply_to_commit2` skip a whole
            // history walk. `optimize` skips the trailing-Compose distribution, which can leave
            // the subtract less collapsed, so use `minimize` here to flatten fully and give
            // `step`'s set-difference the flat form it needs to cancel.
            let f = opt::minimize(to_filter(Op::Subtract(commit_filter.peel(), pcw.peel())));
            let f = propagate_meta(f, meta);
            apply_to_commit2(f, parent, transaction)
        })
        .collect::<anyhow::Result<Option<Vec<_>>>>()?;

    let splice_parents = some_or!(splice_parents, { return Ok(None) });

    Ok(Some(
        splice_parents
            .into_iter()
            .filter(|&oid| oid != gix_hash::ObjectId::null(gix_hash::Kind::Sha1))
            .collect(),
    ))
}

fn per_rev_filter(
    transaction: &cache::Transaction,
    commit: &objects::CommitData,
    filter: Filter,
    commit_filter: Filter,
    parent_filters: Vec<(gix_hash::ObjectId, Filter)>,
) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    // Propagate any meta-options from the outer filter (e.g. :~(gpgsig="norm-lf")[:rev(...)])
    // into the per-commit filter so they are applied during commit rewriting.
    let meta = filter.into_meta();
    let commit_filter = propagate_meta(commit_filter, &meta);

    // Legalize the pins two ways up front (selected, or excluded); they differ iff the filter
    // uses `:pin`. `Select` and `Exclude` are exact complements over the tree at the pin point,
    // so the pinned region stays well-defined even when the pin argument is a generative filter
    // (one whose output is not an in-place subset of its input). Splicing is on unless the
    // "no-splice" history flag is set, and combining it with `:pin` has no well-defined
    // semantics, so reject that rather than guess.
    let legalized_a = legalize_pin(commit_filter.peel(), &|f| to_filter(Op::Select(f)));
    let legalized_b = legalize_pin(commit_filter.peel(), &|f| to_filter(Op::Exclude(f)));
    let uses_pin = legalized_a != legalized_b;
    let no_splice = history::history_flag(meta.get("history").map(String::as_str), "no-splice");
    if uses_pin && !no_splice {
        return Err(anyhow!(
            "combining :pin with history splicing is not supported; \
             set the \"no-splice\" history flag"
        ));
    }

    let parent_object_filter = parent_filters
        .first()
        .map(|(_, parent_filter)| propagate_meta(*parent_filter, &meta));
    let splice_parents = if no_splice {
        vec![]
    } else {
        some_or!(
            compute_splice_parents(transaction, commit_filter, parent_filters, &meta)?,
            { return Ok(None) }
        )
    };

    let normal_parents = commit
        .parent_ids()
        .map(|parent| transaction.get(filter, parent))
        .collect::<anyhow::Result<Option<Vec<gix_hash::ObjectId>>>>()?;
    let normal_parents = some_or!(normal_parents, { return Ok(None) });

    // Special case: `:pin` filter needs to be aware of filtered history
    let pin_details = if let Some(&parent) = normal_parents.first() {
        if uses_pin {
            let pin_subtract = apply(
                transaction,
                opt::optimize(to_filter(Op::Subtract(legalized_a, legalized_b))),
                Rewrite::from_commit_data(commit)?,
            )?;

            let parent_tree_id = history::filtered_parent_tree_id(transaction, parent)?;

            // Re-content the pinned path set from the parent's filtered tree: keep exactly the
            // parent's entries whose path is pinned. Equivalent to the older
            // `populate(pathstree(pin_subtract), parent)` spelling of "select the pinned paths out
            // of the previous tree", but in a single path-intersection pass.
            let pin_overlay = tree::intersect(transaction, parent_tree_id, pin_subtract.tree_id())?;

            Some((pin_subtract.tree_id(), pin_overlay))
        } else {
            None
        }
    } else {
        None
    };

    let original_target = normal_parents
        .first()
        .copied()
        .unwrap_or_else(|| gix_hash::ObjectId::null(gix_hash::Kind::Sha1));
    let mut filtered_parent_ids: Vec<_> =
        normal_parents.into_iter().chain(splice_parents).collect();

    if let Op::Squash = to_op(commit_filter.peel()) {
        // `:SQUASH` as a per-commit filter squashes the commit away, mapping it
        // to the surviving filtered parent with the largest sequence number.
        // Ancestors have strictly smaller sequence numbers, so a parent that
        // has all others as ancestors always wins and nothing gets
        // disconnected; a fixed parent position would instead strand lineages
        // that only join through other parents (subtree sync merges carry the
        // newer subtree tip as their second parent).
        let mut target = None;
        for id in filtered_parent_ids
            .iter()
            .filter(|x| **x != gix_hash::ObjectId::null(gix_hash::Kind::Sha1))
        {
            let seq = cache::compute_sequence_number(transaction, *id)?;
            if target.map(|(top, _)| seq > top).unwrap_or(true) {
                target = Some((seq, *id));
            }
        }
        // Squashing a merge is only lossless when the chosen parent has every
        // other surviving parent in its ancestry; incomparable parents mean
        // two preserved lineages join only inside the squashed region and one
        // of them would silently become unreachable. Fail instead.
        if let Some((_, target_id)) = target {
            for id in filtered_parent_ids.iter().filter(|x| {
                **x != gix_hash::ObjectId::null(gix_hash::Kind::Sha1) && **x != target_id
            }) {
                if !objects::is_descendant_of(transaction.odb(), target_id, *id)? {
                    return Err(anyhow!(
                        "cannot squash {}: its filtered parents {} and {} do not descend \
                         from one another. `:SQUASH` can only preserve a single lineage",
                        commit.id(),
                        target_id,
                        id
                    ));
                }
            }
        }
        return Ok(Some(history::drop_commit(
            commit.id(),
            target.map(|(_, id)| id).into_iter().collect(),
            transaction,
            filter,
        )?));
    }

    let mut tree_data = apply(
        transaction,
        commit_filter,
        Rewrite::from_commit_data(commit)?,
    )?;

    if let Some((pin_subtract, pin_overlay)) = pin_details {
        let with_exclude = tree::subtract(transaction, tree_data.tree_id(), pin_subtract)?;
        let with_overlay = tree::overlay(transaction, pin_overlay, with_exclude)?;

        tree_data = tree_data.with_tree(with_overlay);
    }

    let parent_count_before_object_derefs = filtered_parent_ids.len();
    if !object_deref::append_parents(
        transaction,
        commit,
        commit_filter,
        parent_object_filter,
        tree_data.tree_id(),
        original_target,
        &mut filtered_parent_ids,
    )? {
        return Ok(None);
    }

    let filtered_commit = if filtered_parent_ids.len() > parent_count_before_object_derefs {
        history::create_filtered_commit_with_forced_parents(
            commit,
            filtered_parent_ids,
            tree_data,
            transaction,
            filter,
            commit_filter.into_meta(),
        )
    } else {
        history::create_filtered_commit_with_meta(
            commit,
            filtered_parent_ids,
            tree_data,
            transaction,
            filter,
            commit_filter.into_meta(),
        )
    };
    Some(filtered_commit).transpose()
}

/// Rebuild the stack from `base_oid` to `change_oid`, dropping intermediate commits
/// whose changed paths are disjoint from the tip's changes, then reapply the tip
/// onto the minimised base via a 3-way merge. Returns the new tip OID.
pub fn downstack(
    transaction: &cache::Transaction,
    change_oid: gix_hash::ObjectId,
    base_oid: gix_hash::ObjectId,
) -> anyhow::Result<gix_hash::ObjectId> {
    if !objects::is_descendant_of(transaction.odb(), change_oid, base_oid)? {
        return Err(anyhow!(
            "change {} is not a descendant of base {}",
            change_oid,
            base_oid
        ));
    }

    // Collect commits from base to change (exclusive of base, inclusive of
    // change). On the first-parent spine there is exactly one path, so
    // pruning at the base is the same as excluding its history -- no
    // RangeWalk needed. A base that passes the descendant check but is NOT on
    // the spine would make "the stack from base" ill-defined; error instead
    // of answering.
    let odb = transaction.odb();
    let mut walk = objects::RevWalk::new(odb);
    walk.simplify_first_parent();
    walk.push(change_oid)?;
    let mut seen_base = false;
    // Reverse-topo order: oldest first, `change` last.
    let mut oids = walk.into_topo_vec(|oid| {
        if oid == base_oid {
            seen_base = true;
        }
        oid == base_oid
    })?;
    if !seen_base {
        return Err(anyhow!(
            "base {} is not on the first-parent chain of {}",
            base_oid,
            change_oid
        ));
    }
    oids.reverse();

    if oids.is_empty() {
        return Ok(change_oid);
    }

    let mut commits: Vec<objects::CommitData> = oids
        .into_iter()
        .map(|oid| objects::CommitData::read(odb, oid))
        .collect::<anyhow::Result<Vec<_>>>()?;

    // The last commit is `change`; split it off from the intermediates
    let change_commit = commits.pop().unwrap();

    // Seed the affected dependency set with the change's own deps, then walk
    // intermediates backwards, keeping any commit whose deps intersect.
    let mut affected = downstack_commit_deps(transaction, odb, &change_commit)?;
    let mut needed: Vec<bool> = vec![false; commits.len()];
    for (i, intermediate) in commits.iter().enumerate().rev() {
        let deps = downstack_commit_deps(transaction, odb, intermediate)?;
        if !deps.is_disjoint(&affected) {
            needed[i] = true;
            affected.extend(deps);
        }
    }

    // Rebase needed intermediates forward onto current_base. The rebuilt base's tree is the
    // merge result just written, so no commit read-back is needed between steps.
    let mut current_base_id = base_oid;
    let mut current_base_tree = git::read_tree_id(odb, base_oid)?;
    for (intermediate, is_needed) in commits.iter().zip(needed.iter()) {
        if !is_needed {
            continue;
        }
        let inter_parent = intermediate.first_parent_id().ok_or_else(|| {
            anyhow!(
                "downstack: intermediate {} has no parent",
                intermediate.id()
            )
        })?;
        let new_tree_oid = cached_merge_trees(
            transaction,
            git::read_tree_id(odb, inter_parent)?,
            current_base_tree,
            intermediate.tree_id()?,
        )?;
        let new_oid = history::rewrite_commit(
            odb,
            intermediate,
            &[current_base_id],
            Rewrite::from_tree(new_tree_oid),
            history::GpgsigMode::Preserve,
        )?;
        current_base_id = new_oid;
        current_base_tree = new_tree_oid;
    }

    // Apply the change on top of the minimal base via 3-way merge.
    let change_parent = change_commit
        .first_parent_id()
        .ok_or_else(|| anyhow!("downstack: change {} has no parent", change_commit.id()))?;
    let new_tree_oid = cached_merge_trees(
        transaction,
        git::read_tree_id(odb, change_parent)?,
        current_base_tree,
        change_commit.tree_id()?,
    )?;

    // First-parent is remapped onto the minimal base; any further parents are
    // carried through untouched. A merge commit in the stack is treated as an
    // ordinary linear change (diffed against its first parent), but the rebuilt
    // change keeps its second-parent link so the merge survives the rewrite.
    let mut new_parents = vec![current_base_id];
    new_parents.extend(change_commit.parent_ids().skip(1));

    let new_oid = history::rewrite_commit(
        odb,
        &change_commit,
        &new_parents,
        Rewrite::from_tree(new_tree_oid),
        history::GpgsigMode::Preserve,
    )?;

    Ok(new_oid)
}

/// Memo git2's 3-way `merge_trees` + `write_tree_to` pair within the
/// active transaction. The merged tree oid is a pure function of the three
/// input tree oids (with `MergeOptions::None`), and `split_changes` issues
/// many identical triples across per-tip `downstack` calls; turning each
/// repeat into a hashmap hit is the win. Scoping to the transaction (rather
/// than process-wide) keeps `josh-proxy` from accumulating entries across
/// unrelated operations.
fn cached_merge_trees(
    transaction: &cache::Transaction,
    a: gix_hash::ObjectId,
    b: gix_hash::ObjectId,
    c: gix_hash::ObjectId,
) -> anyhow::Result<gix_hash::ObjectId> {
    // Conventional 3-way identities. When the ancestor matches one side, the
    // merge result is the other side -- common in a clean linear stack where
    // the rebuilt parent's tree already equals the original intermediate's
    // parent tree -- so we skip both the lookup and the merge.
    if a == b {
        return Ok(c);
    }
    if a == c {
        return Ok(b);
    }

    let key = (a, b, c);
    if let Some(hit) = transaction.memo().merge_trees.get(&key) {
        return Ok(hit);
    }
    let oid = objects::merge_trees(transaction.odb(), a, b, c)?;
    transaction.memo().merge_trees.insert(key, oid);
    Ok(oid)
}

/// A dependency token used by `downstack` to decide whether two commits
/// touch the same surface area. `Path` comes from a commit's diff; `Series`
/// comes from a `Change-Series:` trailer and lets unrelated paths be linked
/// explicitly.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) enum DownstackDep {
    Path(String),
    Series(String),
}

/// Cache deps per commit oid within a single transaction. `split_changes`
/// asks for the same intermediate's deps O(N) times across the stack, and a
/// commit's deps set is a pure function of its oid (parent tree + own tree +
/// trailer block) -- so memoising it collapses the duplicated work. The map
/// lives on the transaction so `josh-proxy` doesn't accumulate entries
/// across unrelated operations.
fn downstack_commit_deps(
    transaction: &cache::Transaction,
    odb: &josh_memodb::Odb,
    commit: &objects::CommitData,
) -> anyhow::Result<std::collections::HashSet<DownstackDep>> {
    let oid = commit.id();
    if let Some(hit) = transaction.memo().downstack_deps.get(&oid) {
        return Ok(hit);
    }

    // Use the in-crate `tree::diff_paths` rather than git2's full diff
    // pipeline: it short-circuits subtrees by oid equality, which collapses
    // the typical "stack of single-file commits" deps walk down to a few
    // tree lookups per call. An unreadable first parent is a hard error;
    // only the no-parent case diffs against nothing.
    let parent_tree_id = commit
        .first_parent_id()
        .map(|p| git::read_tree_id(odb, p))
        .transpose()?
        .unwrap_or(gix_hash::ObjectId::null(gix_hash::Kind::Sha1));
    let commit_tree_id = commit.tree_id()?;

    let mut deps = std::collections::HashSet::new();
    for (path, _polarity) in tree::diff_paths(odb, parent_tree_id, commit_tree_id, "")? {
        deps.insert(DownstackDep::Path(path));
    }

    // A non-UTF-8 message reads as empty.
    let message = commit
        .message()
        .ok()
        .and_then(|m| std::str::from_utf8(m).ok())
        .unwrap_or("");
    let (_, series) = crate::trailers::parse_change_meta(message);
    for s in series {
        deps.insert(DownstackDep::Series(s));
    }

    transaction.memo().downstack_deps.insert(oid, deps.clone());
    Ok(deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    fn empty_tree(repo: &gix::Repository) -> gix_hash::ObjectId {
        gix_object::Write::write(
            &repo.objects,
            &gix_object::Tree {
                entries: Vec::new(),
            },
        )
        .unwrap()
    }

    fn build_tree(repo: &gix::Repository, files: &[(&str, &str)]) -> gix_hash::ObjectId {
        let mut builder = repo.edit_tree(empty_tree(repo)).unwrap();
        for (path, content) in files {
            let oid = josh_gix_ext::write_blob(&repo.objects, content.as_bytes()).unwrap();
            builder
                .upsert(*path, gix::objs::tree::EntryKind::Blob, oid)
                .unwrap();
        }
        builder.write().unwrap().detach()
    }

    fn write_commit(
        repo: &gix::Repository,
        tree: gix_hash::ObjectId,
        parents: &[gix_hash::ObjectId],
        message: &str,
    ) -> gix_hash::ObjectId {
        let signature = gix_actor::Signature {
            name: "t".into(),
            email: "t@e".into(),
            time: gix_actor::date::Time {
                seconds: 0,
                offset: 0,
            },
        };
        josh_gix_ext::write_commit(
            &repo.objects,
            tree,
            parents,
            &signature,
            &signature,
            message,
        )
        .unwrap()
    }

    #[test]
    fn src_path_test() {
        assert_eq!(PathBuf::from("x"), src_path(parse(":/x").unwrap()));
        assert_eq!(PathBuf::from("x/y"), src_path(parse(":/x/y").unwrap()));
        assert_eq!(PathBuf::from("x/y"), src_path(parse(":/x::y").unwrap()));
    }

    #[test]
    fn dst_path_test() {
        assert_eq!(PathBuf::from(""), dst_path(parse(":/x").unwrap()));
        assert_eq!(PathBuf::from(""), dst_path(parse(":/x/y").unwrap()));
        assert_eq!(PathBuf::from("y"), dst_path(parse(":/x::y").unwrap()));
        assert_eq!(
            PathBuf::from("a/y"),
            dst_path(parse(":[a=:/x::y/]").unwrap())
        );

        assert_eq!(
            PathBuf::from("c/a"),
            dst_path(parse(":[a=:/x::y/,a/b=:/i]:prefix=c").unwrap())
        );
    }

    #[test]
    fn invert_filter_parsing_test() {
        // Test that :invert[X] syntax parses correctly
        let filter = parse(":invert[:/sub1]").unwrap();
        // Verify it's not empty
        assert_ne!(filter, Filter::new().empty());

        // Test with prefix filter (inverse of subdir)
        let filter2 = parse(":invert[:prefix=sub1]").unwrap();
        assert_ne!(filter2, Filter::new().empty());

        // Test that it produces the correct inverse
        let filter3 = parse(":invert[:/sub1]").unwrap();
        let spec_str = spec(filter3);
        // Should produce prefix (inverse of subdir)
        assert!(spec_str.contains("prefix") || !spec_str.is_empty());

        // Test with multiple filters in compose
        let filter4 = parse(":invert[:/sub1,:/sub2]").unwrap();
        assert_ne!(filter4, Filter::new().empty());
    }

    #[test]
    fn scope_filter_parsing_test() {
        // Test that :<X>[Y] syntax parses correctly
        let filter = parse(":<:/sub1>[:/file1]").unwrap();
        // Just verify parsing succeeds (filter may optimize to empty in some cases)
        let _ = filter;

        // Test with multiple filters in compose
        let filter2 = parse(":<:/sub1>[:/file1,:/file2]").unwrap();
        let _ = filter2;

        // Test with prefix filter
        let filter3 = parse(":<:prefix=sub1>[:prefix=file1]").unwrap();
        let _ = filter3;

        // Test with exclude
        let filter4 = parse(":<:/sub1>[:exclude[::file1]]").unwrap();
        let _ = filter4;

        // Test that it expands to chain structure by checking spec output
        let filter5 = parse(":<:/sub1>[:/file1]").unwrap();
        let spec_str = spec(filter5);
        // The spec should contain the chain representation
        assert!(!spec_str.is_empty());
    }

    #[test]
    fn meta_filter_parsing_test() {
        // Test basic metadata parsing
        let filter = parse(":~(key1=\"value1\")[:/sub1]").unwrap();
        assert_ne!(filter, Filter::new().empty());
        let spec_str = spec(filter);
        assert_eq!(spec_str, ":~(key1=\"value1\")[:/sub1]");

        // Test with multiple metadata entries
        let filter2 = parse(":~(key1=\"value1\",key2=\"value2\")[:/sub1]").unwrap();
        assert_ne!(filter2, Filter::new().empty());
        let spec_str2 = spec(filter2);
        assert_eq!(spec_str2, ":~(key1=\"value1\",key2=\"value2\")[:/sub1]");

        // Test round-trip: parse -> spec -> parse -> spec should match
        let test_cases = vec![
            (":~(key1=\"value1\")[:/sub1]", ":~(key1=\"value1\")[:/sub1]"),
            (
                ":~(key1=\"value1\",key2=\"value2\")[:/sub1]",
                ":~(key1=\"value1\",key2=\"value2\")[:/sub1]",
            ),
            (":~(a=\"b\")[:/x]", ":~(a=\"b\")[:/x]"),
        ];

        for (test_input, expected_spec) in test_cases {
            let filter = parse(test_input).unwrap();
            let spec_str = spec(filter);
            assert_eq!(
                spec_str, expected_spec,
                "Spec mismatch for input '{}'",
                test_input
            );

            let reparsed = parse(&spec_str).unwrap();
            let respec_str = spec(reparsed);
            // The specs should match exactly since metadata entries are stored in BTreeMap (sorted)
            assert_eq!(
                spec_str, respec_str,
                "Round-trip failed for input '{}':\n  Original spec: {}\n  Reparsed spec: {}",
                test_input, spec_str, respec_str
            );
        }
    }

    #[test]
    fn meta_filter_tree_roundtrip_test() {
        use josh_filter::persist::{as_tree, from_tree};

        let test_dir = tempfile::tempdir().unwrap();
        let repo = gix::init(test_dir.path()).unwrap();

        // Create a metadata filter
        let mut meta = std::collections::BTreeMap::new();
        meta.insert("key1".to_string(), "value1".to_string());
        meta.insert("key2".to_string(), "value2".to_string());
        let inner_filter = parse(":/sub1").unwrap();
        let meta_filter = to_filter(Op::Meta(meta.clone(), inner_filter));

        // Serialize to tree
        let tree_oid = as_tree(&repo.objects, meta_filter).unwrap();

        // Deserialize from tree
        let deserialized_filter = from_tree(&repo.objects, tree_oid).unwrap();

        // Verify the specs match
        let original_spec = spec(meta_filter);
        let deserialized_spec = spec(deserialized_filter);
        assert_eq!(
            original_spec, deserialized_spec,
            "Tree round-trip failed:\n  Original spec: {}\n  Deserialized spec: {}",
            original_spec, deserialized_spec
        );
    }

    // Apply-based correctness oracle for the optimizer's Subtract handling: applying the
    // optimized filter to a tree must produce the same tree as applying the unoptimized filter
    // (`apply` is the ground-truth interpreter), and optimizing an invertible filter must keep it
    // invertible (the workspace machinery inverts optimized filters).
    #[test]
    fn subtract_optimizer_apply_oracle() {
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();

        let mut files = [
            "d1/s1/f0",
            "d1/s1/f1",
            "d2/s2/f0",
            "d2/s2/f1",
            "d3/s3/f0",
            "sub1/file1",
            "sub1/file2",
            "sub2/subsub/file2",
        ]
        .map(|path| (path, path))
        .to_vec();
        let ws_content = ":/sub1::file1\n:/sub1::file2\n::sub2/subsub/\n";
        files.extend([
            ("ws/workspace.josh", ws_content),
            ("ws2/workspace.josh", ws_content),
        ]);
        let tree = build_tree(&repo, &files);

        let cachestack = std::sync::Arc::new(
            cache::CacheStack::new().with_backend(cache::SledCacheBackend::new(td.path())),
        );
        let ctx = cache::TransactionContext::new(td.path(), cachestack);
        let t = ctx.open().unwrap();

        let apply_tree = |f: Filter| -> anyhow::Result<gix_hash::ObjectId> {
            Ok(apply(&t, f, Rewrite::from_tree(tree))?.tree_id())
        };

        // The pin-legalisation subtract, built exactly like per_rev_filter.
        let files: Vec<Filter> = ["d1/s1/f0", "d1/s1/f1", "d2/s2/f0", "d2/s2/f1", "d3/s3/f0"]
            .iter()
            .map(|p| Filter::new().file(p))
            .collect();
        let wide = josh_filter::compose(&files);
        let pins = josh_filter::compose(&[Filter::new().file("d1/s1/f0")]);
        let cf = wide.pin(pins);
        let pin_sub = to_filter(Op::Subtract(
            legalize_pin(cf.peel(), &|f| to_filter(Op::Select(f))),
            legalize_pin(cf.peel(), &|f| to_filter(Op::Exclude(f))),
        ));

        let mut cases = vec![pin_sub];
        for s in [
            ":workspace=ws",
            ":workspace=ws2",
            ":subtract[:/sub1,::ws/]",
            ":subtract[:[::sub1/,::sub2/],::sub1/]",
            ":subtract[:/d1,:/d1/s1]",
            ":subtract[:[a=:/sub1,b=:/sub2],:[a=:/sub1]]",
        ] {
            cases.push(parse(s).unwrap());
        }
        // The nested subtract the workspace history machinery builds and then inverts.
        let contents = parse(":[:/sub1::file1,:/sub1::file2,::sub2/subsub/]").unwrap();
        let wsj = parse(":/ws::workspace.josh").unwrap();
        cases.push(to_filter(Op::Subtract(
            to_filter(Op::Subtract(contents, wsj)),
            to_filter(Op::Subdir(std::path::PathBuf::from("ws"))),
        )));

        // A generative Insert ignores its input, so a chain that becomes empty before it must not
        // collapse to `Empty`. These filters have to be built as raw ASTs: `parse` optimizes, which
        // would apply (and previously mis-apply) the very rule under test.
        let ins = |p: &str, c: &str| {
            to_filter(Op::Insert(
                std::path::PathBuf::from(p),
                InsertContent::Inline(c.to_string()),
            ))
        };
        // Chain[Empty, Insert] -- the interior emptiness comes from an explicit `Empty`.
        cases.push(to_filter(Op::Chain(vec![
            to_filter(Op::Empty),
            ins("x", "y"),
        ])));
        // Chain[Prefix(p), Subdir(q), Insert] -- the interior emptiness comes from the
        // prefix/subdir-mismatch rule (`:prefix=p:/q` is always empty).
        cases.push(to_filter(Op::Chain(vec![
            to_filter(Op::Prefix(std::path::PathBuf::from("p"))),
            to_filter(Op::Subdir(std::path::PathBuf::from("q"))),
            ins("x", "y"),
        ])));

        // Chain[Compose[Subdir(d1), Subdir(d2)], Exclude(File(s2/f0, s1/f0))]. `File` reads its
        // source (`s1/f0`, present only under d1) from the *composed* tree, so distributing the
        // trailing `Exclude(File)` into each branch changes the result: sequentially the merged
        // tree contains `s1/f0`, so `File` recreates `s2/f0` and `Exclude` drops it; distributed,
        // the d2 branch has no `s1/f0`, so nothing is excluded and `s2/f0` survives.
        cases.push(to_filter(Op::Chain(vec![
            to_filter(Op::Compose(vec![
                to_filter(Op::Subdir(std::path::PathBuf::from("d1"))),
                to_filter(Op::Subdir(std::path::PathBuf::from("d2"))),
            ])),
            to_filter(Op::Exclude(to_filter(Op::File(
                std::path::PathBuf::from("s2/f0"),
                std::path::PathBuf::from("s1/f0"),
            )))),
        ])));

        for sub in cases {
            // Both `optimize` and `minimize` run the rules under test, so exercise both.
            for (name, optimized) in [
                ("optimize", opt::optimize(sub)),
                ("minimize", opt::minimize(sub)),
            ] {
                match (apply_tree(sub), apply_tree(optimized)) {
                    (Ok(g), Ok(o)) => {
                        assert_eq!(g, o, "{name} changed result for {sub:?} -> {optimized:?}")
                    }
                    (Err(ge), _) => panic!("ground-truth apply failed for {sub:?}: {ge}"),
                    (_, Err(oe)) => {
                        panic!("{name} apply failed for {sub:?} -> {optimized:?}: {oe}")
                    }
                }
                if invert(sub).is_ok() {
                    assert!(
                        invert(optimized).is_ok(),
                        "{name} broke invertibility of {sub:?} -> {optimized:?}"
                    );
                }
            }
        }
    }

    // `downstack` minimizes a change against a base by reparenting it onto a
    // rebuilt minimal base. A merge commit in the stack is treated as an
    // ordinary linear change (diffed against its first parent), but the rewrite
    // must carry its remaining parents through so the merge survives. Non-merge
    // changes stay single-parent.
    #[test]
    fn downstack_keeps_merge_second_parent() {
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();

        let mk_tree = |files: &[(&str, &str)]| build_tree(&repo, files);
        let mk_commit = |tree: gix_hash::ObjectId, parents: &[gix_hash::ObjectId], msg: &str| {
            write_commit(&repo, tree, parents, msg)
        };

        // base <- side, and a merge of the two is the change being published.
        let base = mk_commit(mk_tree(&[("a", "1")]), &[], "base");
        let side = mk_commit(mk_tree(&[("a", "1"), ("s", "s")]), &[base], "side work");
        let merge = mk_commit(
            mk_tree(&[("a", "1"), ("m", "m")]),
            &[base, side],
            "merge change",
        );

        let cachestack = std::sync::Arc::new(
            cache::CacheStack::new().with_backend(cache::SledCacheBackend::new(td.path())),
        );
        let ctx = cache::TransactionContext::new(td.path(), cachestack);
        let t = ctx.open().unwrap();

        let out =
            objects::CommitData::read(&repo.objects, downstack(&t, merge, base).unwrap()).unwrap();
        let parents = out.parent_ids().collect::<Vec<_>>();
        assert_eq!(parents.len(), 2, "merge change lost its second parent");
        assert_eq!(parents[0], base, "first parent should be the minimal base");
        assert_eq!(parents[1], side, "second parent should be preserved");

        // A single-parent change is unaffected by the parent-preserving rewrite.
        let linear = mk_commit(mk_tree(&[("a", "1"), ("n", "n")]), &[base], "linear change");
        let out_linear =
            objects::CommitData::read(&repo.objects, downstack(&t, linear, base).unwrap()).unwrap();
        assert_eq!(out_linear.parent_count(), 1);
    }
    // josh-changes builds changes-ref writes on `unapply` with a
    // `subdir(p).prefix(p)` filter (self-inverse: "exclude previous value under
    // p, overlay the new view"). These cover the edges the push path never
    // hits: an absent base ref, and deletion via an empty view.
    #[test]
    fn unapply_subdir_prefix_leaf_write_and_delete() {
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();

        let cachestack = std::sync::Arc::new(
            cache::CacheStack::new().with_backend(cache::SledCacheBackend::new(td.path())),
        );
        let ctx = cache::TransactionContext::new(td.path(), cachestack);
        let t = ctx.open().unwrap();

        let f = Filter::new().subdir("a/b").prefix("a/b");
        // The filter must be invertible for the generic unapply path.
        assert!(invert(f).is_ok());

        // Result trees live in the transaction's odb, so assert through
        // get_path_entry rather than walking the tree.
        let blob_id = |content: &str| {
            josh_gix_ext::write_blob(&repo.objects, content.as_bytes())
                .unwrap()
                .to_string()
        };
        let entry_id = |tree: gix_hash::ObjectId, path: &str| -> Option<String> {
            tree::get_path_entry(&t, t.odb(), tree, Path::new(path))
                .unwrap()
                .map(|e| e.oid.to_string())
        };

        // Leaf write onto an absent base (ref does not exist yet): the result
        // is the view itself.
        let view = build_tree(&repo, &[("a/b/c.txt", "new")]);
        let merged = unapply(&t, f, view, tree::empty_id(), None).unwrap();
        assert_eq!(merged, view);

        // Leaf write over an existing base: content under a/b is replaced,
        // everything else is preserved.
        let base = build_tree(&repo, &[("x.txt", "keep"), ("a/b/old.txt", "old")]);
        let merged = unapply(&t, f, view, base, None).unwrap();
        assert_eq!(entry_id(merged, "x.txt"), Some(blob_id("keep")));
        assert_eq!(entry_id(merged, "a/b/c.txt"), Some(blob_id("new")));
        assert_eq!(entry_id(merged, "a/b/old.txt"), None);
        // Leaf write where the base exists but the selected path does not
        // (the common new-change case): the view is merged in, the rest kept.
        let base_no_ns = build_tree(&repo, &[("x.txt", "keep")]);
        let merged = unapply(&t, f, view, base_no_ns, None).unwrap();
        assert_eq!(entry_id(merged, "x.txt"), Some(blob_id("keep")));
        assert_eq!(entry_id(merged, "a/b/c.txt"), Some(blob_id("new")));
        // Round-trip: applying the filter to the merged tree yields the view.
        let roundtrip = apply(&t, f, Rewrite::from_tree(merged)).unwrap();
        assert_eq!(roundtrip.tree_id(), view);

        // Empty view deletes the selected path only.
        let deleted = unapply(&t, f, tree::empty_id(), base, None).unwrap();
        assert_eq!(entry_id(deleted, "x.txt"), Some(blob_id("keep")));
        assert_eq!(entry_id(deleted, "a/b"), None);

        // The write shape store.rs uses for blob leaves: filter on the parent
        // directory (`subdir` on the leaf itself yields an empty tree for
        // blobs), insert the leaf into the filtered subset, merge back.
        let subset = apply(&t, f, Rewrite::from_tree(base)).unwrap().tree_id();
        let view = tree::insert_oid(
            t.odb(),
            subset,
            Path::new("a/b/c.txt"),
            josh_gix_ext::write_blob(&repo.objects, b"new").unwrap(),
            0o0100644,
        )
        .unwrap();
        let merged = unapply(&t, f, view, base, None).unwrap();
        assert_eq!(entry_id(merged, "x.txt"), Some(blob_id("keep")));
        assert_eq!(entry_id(merged, "a/b/old.txt"), Some(blob_id("old")));
        assert_eq!(entry_id(merged, "a/b/c.txt"), Some(blob_id("new")));

        // Blob-leaf deletion in the same shape: zero-oid insert into the
        // subset removes the entry.
        let view = tree::insert_oid(
            t.odb(),
            subset,
            Path::new("a/b/old.txt"),
            gix_hash::ObjectId::null(gix_hash::Kind::Sha1),
            0,
        )
        .unwrap();
        let deleted = unapply(&t, f, view, base, None).unwrap();
        assert_eq!(entry_id(deleted, "x.txt"), Some(blob_id("keep")));
        assert_eq!(entry_id(deleted, "a/b/old.txt"), None);
    }

    // Same contract for a deeper, multi-component path (`outbox/votes`-style):
    // subdir/prefix accept slashes, and so does their inverse.
    #[test]
    fn unapply_multi_component_path() {
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();

        let cachestack = std::sync::Arc::new(
            cache::CacheStack::new().with_backend(cache::SledCacheBackend::new(td.path())),
        );
        let ctx = cache::TransactionContext::new(td.path(), cachestack);
        let t = ctx.open().unwrap();

        let f = Filter::new().subdir("ns/sub/leaf").prefix("ns/sub/leaf");
        assert!(invert(f).is_ok());

        let base = build_tree(
            &repo,
            &[("ns/sub/leaf/old", "old"), ("ns/keep/f.txt", "keep")],
        );
        let view = build_tree(&repo, &[("ns/sub/leaf/new", "new")]);
        let merged = unapply(&t, f, view, base, None).unwrap();

        let roundtrip = apply(&t, f, Rewrite::from_tree(merged)).unwrap();
        assert_eq!(roundtrip.tree_id(), view);

        let sibling = apply(
            &t,
            Filter::new().subdir("ns/keep").prefix("ns/keep"),
            Rewrite::from_tree(merged),
        )
        .unwrap();
        assert_eq!(
            sibling.tree_id(),
            build_tree(&repo, &[("ns/keep/f.txt", "keep")]),
            "sibling subtree must survive"
        );
    }
    struct FixedResolver(gix_hash::ObjectId);

    impl josh_filter::ObjectResolver for FixedResolver {
        fn resolve(
            &self,
            _kind: josh_filter::ObjectKind,
            revision: &str,
        ) -> anyhow::Result<Option<gix_hash::ObjectId>> {
            Ok(match revision {
                "baseline" | "" => Some(self.0),
                _ => None,
            })
        }
    }

    fn test_transaction(repo: &gix::Repository) -> cache::Transaction {
        cache::TransactionContext::new(repo.path(), std::sync::Arc::new(cache::CacheStack::new()))
            .open()
            .unwrap()
    }

    #[test]
    fn missing_stored_definition_resolves_to_empty() {
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let source_tree = build_tree(&repo, &[("kept", "content")]);
        let transaction = test_transaction(&repo);

        let resolved = resolve_repository_filters(
            &transaction,
            Filter::new().stored("optional"),
            write_commit(&repo, source_tree, &[], "source"),
            &parse,
        )
        .unwrap();
        let rewritten = apply(&transaction, resolved, Rewrite::from_tree(source_tree)).unwrap();

        assert_eq!(rewritten.tree_id(), tree::empty_id());
    }

    #[test]
    fn normal_stored_filter_resolves_input_relative_fallback() {
        if !experimental_features_enabled() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let parent_tree = build_tree(&repo, &[("selected", "parent")]);
        let parent = write_commit(&repo, parent_tree, &[], "parent");
        let current_tree = build_tree(
            &repo,
            &[
                ("selected", "current"),
                ("defs/parent.josh", ":$.={#baseline|#^}\n"),
            ],
        );
        let current = write_commit(&repo, current_tree, &[parent], "current");
        let transaction = test_transaction(&repo);
        assert!(
            compute_warnings(
                &transaction,
                Filter::new().stored("defs/parent"),
                current_tree,
                Some(current),
            )
            .is_empty()
        );

        let filtered =
            apply_to_commit(Filter::new().stored("defs/parent"), current, &transaction).unwrap();
        let filtered_tree = objects::CommitData::read(transaction.odb(), filtered)
            .unwrap()
            .tree_id()
            .unwrap();

        assert_eq!(
            tree::get_blob(
                &transaction,
                transaction.odb(),
                filtered_tree,
                Path::new("selected"),
            ),
            "parent"
        );
        assert_eq!(
            tree::get_blob(
                &transaction,
                transaction.odb(),
                filtered_tree,
                Path::new("defs/parent.josh"),
            ),
            ":$.={#baseline|#^}\n"
        );
    }

    fn filtered_view_tree(
        transaction: &cache::Transaction,
        commit: gix_hash::ObjectId,
    ) -> gix_hash::ObjectId {
        if commit.is_null() {
            tree::empty_id()
        } else {
            objects::CommitData::read(transaction.odb(), commit)
                .unwrap()
                .tree_id()
                .unwrap()
        }
    }

    #[test]
    fn unresolvable_revision_empties_the_whole_view() {
        if !experimental_features_enabled() {
            return;
        }
        for (filter, definition_path) in [
            (Filter::new().stored("defs/context"), "defs/context.josh"),
            (Filter::new().workspace("ws"), "ws/workspace.josh"),
        ] {
            for (operation, has_parent) in [
                (":exclude[:$.={#^}]", false),
                (":exclude[:$.={#^2}]", true),
                (":exclude[:$.={#missing}]", false),
                (":exclude[:$.={#missing|#^}]", false),
                (":rev(=={@^}::secret)", false),
                (":rev(=={@missing}::secret)", false),
                (":rev(=={@missing|@^2}::secret)", true),
            ] {
                let td = tempfile::tempdir().unwrap();
                let repo = gix::init_bare(td.path()).unwrap();
                let definition = format!(":[::valid,{operation}]\n");
                let source_tree = build_tree(
                    &repo,
                    &[
                        ("valid", "otherwise selected"),
                        ("secret", "must not become visible"),
                        ("ws/local", "workspace base"),
                        (definition_path, &definition),
                    ],
                );
                let root = write_commit(&repo, source_tree, &[], "root");
                let input = if has_parent {
                    write_commit(&repo, source_tree, &[root], "single parent")
                } else {
                    root
                };
                let transaction = test_transaction(&repo);
                for _ in 0..2 {
                    let filtered = apply_to_commit(filter, input, &transaction).unwrap();
                    assert_eq!(
                        filtered_view_tree(&transaction, filtered),
                        tree::empty_id(),
                        "{definition_path}: {operation}"
                    );
                    let warnings = compute_warnings(&transaction, filter, source_tree, Some(input));
                    assert_eq!(warnings.len(), 1, "{warnings:?}");
                    assert!(warnings[0].contains("whole view is empty"), "{warnings:?}");
                    assert!(warnings[0].contains(definition_path), "{warnings:?}");
                }
            }
        }
    }

    #[test]
    fn unresolvable_revision_propagates_through_enclosing_filters() {
        if !experimental_features_enabled() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let source_tree = build_tree(
            &repo,
            &[
                ("valid", "otherwise selected"),
                ("secret", "must not become visible"),
                ("sibling", "outside the failing definition"),
                ("ws/local", "workspace base"),
                ("defs/inner.josh", ":[::valid,:exclude[:$.={#^}]]\n"),
                ("innerws/workspace.josh", ":$.={#^}\n"),
                ("defs/outer.josh", ":[::sibling,:exclude[:+defs/inner]]\n"),
                (
                    "ws/workspace.josh",
                    ":[::sibling,:subtract[:/,:+defs/inner]]\n",
                ),
                (
                    "defs/generated.star",
                    "filter = filter.stored(\"defs/inner\")\n",
                ),
            ],
        );
        let root = write_commit(&repo, source_tree, &[], "root");
        let transaction = test_transaction(&repo);
        for spec in [
            ":+defs/outer",
            ":workspace=ws",
            ":exclude[:+defs/inner]",
            ":exclude[:exclude[:+defs/inner]]",
            ":subtract[:/,:+defs/inner]",
            ":[::sibling,:+defs/inner]",
            ":[ :/, :+defs/inner]",
            ":+defs/inner:$revived=\"must not appear\"",
            ":exclude[:workspace=innerws]",
            ":[::sibling,:workspace=innerws]",
            ":#captured[:+defs/inner]",
            ":!defs/generated[]",
            ":!defs/generated[:+defs/inner]",
        ] {
            let filter = parse(spec).unwrap();
            for _ in 0..2 {
                let filtered = apply_to_commit(filter, root, &transaction).unwrap();
                assert_eq!(
                    filtered_view_tree(&transaction, filtered),
                    tree::empty_id(),
                    "{spec}"
                );
                let warnings = compute_warnings(&transaction, filter, source_tree, Some(root));
                assert_eq!(warnings.len(), 1, "{spec}: {warnings:?}");
                assert!(warnings[0].contains("{#^}"), "{spec}: {warnings:?}");
                assert!(
                    warnings[0].contains("has no parent 1"),
                    "{spec}: {warnings:?}"
                );
            }
        }
    }

    #[test]
    fn unresolvable_revision_recovers_and_empties_again_across_history() {
        if !experimental_features_enabled() {
            return;
        }
        for (filter, definition_path, output_path, workspace) in [
            (
                Filter::new().stored("defs/context"),
                "defs/context.josh",
                "defs/context.josh",
                false,
            ),
            (
                Filter::new().workspace("ws"),
                "ws/workspace.josh",
                "workspace.josh",
                true,
            ),
        ] {
            let td = tempfile::tempdir().unwrap();
            let repo = gix::init_bare(td.path()).unwrap();
            let definition = "selected = :$.={#baseline|#^2}:/payload\n";
            let source_tree = build_tree(
                &repo,
                &[
                    ("payload/value", "current"),
                    ("ws/local", "workspace base"),
                    (definition_path, definition),
                ],
            );
            let root = write_commit(&repo, source_tree, &[], "root");
            let single = write_commit(&repo, source_tree, &[root], "single parent");
            let other_tree = build_tree(&repo, &[("payload/value", "second parent")]);
            let other = write_commit(&repo, other_tree, &[], "other root");
            let merge = write_commit(&repo, source_tree, &[single, other], "merge");
            let tip = write_commit(&repo, source_tree, &[merge], "single parent again");
            let transaction = test_transaction(&repo);
            let mut expected = vec![
                (output_path, definition),
                ("selected/value", "second parent"),
            ];
            if workspace {
                expected.push(("local", "workspace base"));
            }
            let resolved_tree = build_tree(&repo, &expected);

            // The input tree and definition never change; only ancestry changes resolution.
            for (input, expected_tree) in [
                (root, tree::empty_id()),
                (single, tree::empty_id()),
                (merge, resolved_tree),
                (tip, tree::empty_id()),
                (merge, resolved_tree),
                (root, tree::empty_id()),
            ] {
                let filtered = apply_to_commit(filter, input, &transaction).unwrap();
                assert_eq!(
                    filtered_view_tree(&transaction, filtered),
                    expected_tree,
                    "{definition_path} at {input}"
                );
                assert_eq!(
                    compute_revision_warning(&transaction, filter, source_tree, Some(input))
                        .is_some(),
                    expected_tree == tree::empty_id(),
                    "{definition_path} at {input}"
                );
            }

            let filtered_tip = apply_to_commit(filter, tip, &transaction).unwrap();
            let filtered_merge = apply_to_commit(filter, merge, &transaction).unwrap();
            assert!(!filtered_tip.is_null());
            assert!(
                objects::is_descendant_of(transaction.odb(), filtered_tip, filtered_merge).unwrap()
            );

            // Reusing the cached empty-tree commit must not let a later generative step
            // revive the view.
            let chain = filter.chain(parse(":$revived=\"generated\"").unwrap());
            let generated_tree = build_tree(&repo, &[("revived", "generated")]);
            for (input, expected_tree) in [
                (tip, tree::empty_id()),
                (merge, generated_tree),
                (tip, tree::empty_id()),
            ] {
                let filtered = apply_to_commit(chain, input, &transaction).unwrap();
                assert_eq!(
                    filtered_view_tree(&transaction, filtered),
                    expected_tree,
                    "chained {definition_path} at {input}"
                );
            }
        }
    }

    #[test]
    fn unresolvable_revision_rejects_reverse_edits() {
        if !experimental_features_enabled() {
            return;
        }
        for (filter, source_path, output_path, definition) in [
            (
                Filter::new().stored("defs/context"),
                "defs/context.josh",
                "defs/context.josh",
                ":+defs/inner\n",
            ),
            (
                Filter::new().workspace("ws"),
                "ws/workspace.josh",
                "workspace.josh",
                ":$.={#^}\n",
            ),
        ] {
            let td = tempfile::tempdir().unwrap();
            let repo = gix::init_bare(td.path()).unwrap();
            let source_tree = build_tree(
                &repo,
                &[
                    (source_path, definition),
                    ("defs/inner.josh", ":$.={#^}\n"),
                    ("secret", "original"),
                ],
            );
            let root = write_commit(&repo, source_tree, &[], "root");
            let edited_tree = build_tree(
                &repo,
                &[
                    (output_path, definition),
                    ("defs/inner.josh", ":$.={#^}\n"),
                    ("secret", "attempted overwrite"),
                ],
            );
            let edited = write_commit(&repo, edited_tree, &[], "edit");
            let transaction = test_transaction(&repo);
            for _ in 0..2 {
                let error = unapply(
                    &transaction,
                    filter,
                    edited_tree,
                    source_tree,
                    Some((edited, root)),
                )
                .unwrap_err();
                assert!(is_unresolved_revision(&error), "{error:#}");
                let diagnostic = format!("{error:#}");
                assert!(diagnostic.contains("{#^}"), "{diagnostic}");
                assert!(diagnostic.contains("has no parent 1"), "{diagnostic}");
            }
        }
    }

    #[test]
    fn reverse_workspace_resolves_definitions_before_inverting() {
        if !experimental_features_enabled() {
            return;
        }
        for definition in [
            "a = :rev(=={@}:/src,_:/hidden)\n",
            "a = :rev(=={@}:/src:exclude[:$.={#}:/src::protected],_:empty)\n",
            "a = :+defs/revision\n",
            "a = :workspace=inner\n",
        ] {
            let td = tempfile::tempdir().unwrap();
            let repo = gix::init_bare(td.path()).unwrap();
            let parent_tree = build_tree(
                &repo,
                &[
                    ("src/file", "original"),
                    ("src/protected", "protected"),
                    ("hidden/file", "hidden"),
                    ("ws/workspace.josh", definition),
                    ("defs/revision.josh", ":rev(=={@}:/src,_:/hidden)\n"),
                    ("inner/workspace.josh", ":rev(=={@}:/src,_:/hidden)\n"),
                ],
            );
            let root = write_commit(&repo, parent_tree, &[], "root");
            let parent = write_commit(&repo, parent_tree, &[root], "parent");
            let transaction = test_transaction(&repo);
            let filter = Filter::new().workspace("ws");
            let filtered_parent = apply_to_commit(filter, parent, &transaction).unwrap();
            let edited_blob = objects::write_blob(transaction.odb(), b"edited").unwrap();
            let edited_tree = tree::insert_oid(
                transaction.odb(),
                filtered_view_tree(&transaction, filtered_parent),
                Path::new("a/file"),
                edited_blob,
                0o100644,
            )
            .unwrap();
            let edited = write_commit(&repo, edited_tree, &[filtered_parent], "edit");
            let reversed = unapply(
                &transaction,
                filter,
                edited_tree,
                parent_tree,
                Some((edited, parent)),
            )
            .unwrap();
            let expected = tree::insert_oid(
                transaction.odb(),
                parent_tree,
                Path::new("src/file"),
                edited_blob,
                0o100644,
            )
            .unwrap();
            assert_eq!(reversed, expected, "{definition}");

            let reconstructed = write_commit(&repo, reversed, &[parent], "edit");
            let refiltered = apply_to_commit(filter, reconstructed, &transaction).unwrap();
            assert_eq!(
                filtered_view_tree(&transaction, refiltered),
                edited_tree,
                "{definition}"
            );
        }
    }

    #[test]
    fn reverse_workspace_rejects_noninvertible_resolved_definition() {
        if !experimental_features_enabled() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let parent_tree = build_tree(
            &repo,
            &[("src/file", "original"), ("ws/workspace.josh", ":/src\n")],
        );
        let parent = write_commit(&repo, parent_tree, &[], "parent");
        let edited_tree = build_tree(
            &repo,
            &[
                ("file", "edited"),
                ("workspace.josh", ":rev(=={@}:PATHS,_:/src)\n"),
            ],
        );
        let edited = write_commit(&repo, edited_tree, &[], "edit");
        let transaction = test_transaction(&repo);
        let error = unapply(
            &transaction,
            Filter::new().workspace("ws"),
            edited_tree,
            parent_tree,
            Some((edited, parent)),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Invalid workspace: not reversible");
    }

    #[test]
    fn reverse_stored_filter_resolves_selectors_against_forward_input() {
        if !experimental_features_enabled() {
            return;
        }
        for definition in [
            "a = :/sub1:exclude[:$.={#}:/sub1::file1]\n",
            "a = :/sub1:select[:$.={#}:/sub1::file4]\n",
        ] {
            let td = tempfile::tempdir().unwrap();
            let repo = gix::init_bare(td.path()).unwrap();
            let parent_tree = build_tree(
                &repo,
                &[
                    ("sub1/file1", "hidden"),
                    ("sub1/file4", "visible"),
                    ("st/config.josh", definition),
                ],
            );
            let parent = write_commit(&repo, parent_tree, &[], "parent");
            let transaction = test_transaction(&repo);
            let stored = Filter::new().stored("st/config");
            let filtered_parent = apply_to_commit(stored, parent, &transaction).unwrap();
            let filtered_tree = build_tree(
                &repo,
                &[
                    ("a/file1", "attempted overwrite"),
                    ("a/file4", "edited"),
                    ("st/config.josh", definition),
                ],
            );
            let filtered = write_commit(&repo, filtered_tree, &[filtered_parent], "edit");

            let reversed = unapply(
                &transaction,
                stored,
                filtered_tree,
                parent_tree,
                Some((filtered, parent)),
            )
            .unwrap();

            assert_eq!(
                tree::get_blob(
                    &transaction,
                    transaction.odb(),
                    reversed,
                    Path::new("sub1/file1"),
                ),
                "hidden",
                "{definition}"
            );
            assert_eq!(
                tree::get_blob(
                    &transaction,
                    transaction.odb(),
                    reversed,
                    Path::new("sub1/file4"),
                ),
                "edited",
                "{definition}"
            );
        }
    }

    #[test]
    fn contextual_resolution_handles_stored_workspace_and_nested_definitions() {
        if !experimental_features_enabled() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let baseline_tree = build_tree(&repo, &[("selected", "baseline")]);
        let source_tree = build_tree(
            &repo,
            &[
                ("defs/base.josh", ":$.={#baseline}\n"),
                ("defs/nested.josh", ":+defs/base\n"),
                ("ws/workspace.josh", ":+defs/nested\n"),
            ],
        );
        let transaction = test_transaction(&repo);
        let resolver = FixedResolver(baseline_tree);
        let parser = |spec: &str| josh_filter::parse_with_resolver(spec, &resolver);
        let filter = compose(&[
            Filter::new().stored("defs/nested"),
            Filter::new().workspace("ws"),
        ]);

        let resolved = resolve_repository_filters(
            &transaction,
            filter,
            write_commit(&repo, source_tree, &[], "source"),
            &parser,
        )
        .unwrap();
        assert!(!needs_repository_resolution(resolved));
        let rendered = pretty(resolved, 0);
        assert!(rendered.contains(&baseline_tree.to_string()));
        assert!(rendered.contains("base.josh"), "{rendered}");
        assert!(rendered.contains("workspace.josh"));
    }

    #[test]
    fn contextual_chain_loads_definitions_from_intermediate_tree() {
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let source_tree = build_tree(
            &repo,
            &[
                ("defs/pick.josh", ":/old\n"),
                ("old/value", "old"),
                ("new/value", "new"),
            ],
        );
        let replacement_tree = build_tree(
            &repo,
            &[
                ("defs/pick.josh", ":/new\n"),
                ("old/value", "old"),
                ("new/value", "new"),
            ],
        );
        let transaction = test_transaction(&repo);
        let filter = parse(&format!(":$.={replacement_tree}:+defs/pick")).unwrap();

        let resolved = resolve_repository_filters(
            &transaction,
            filter,
            write_commit(&repo, source_tree, &[], "source"),
            &parse,
        )
        .unwrap();
        let rendered = pretty(resolved, 0);
        assert!(rendered.contains(":/new"));
        assert!(!rendered.contains(":/old"));
    }

    #[test]
    fn contextual_definition_errors_are_strict_and_cache_local() {
        if !experimental_features_enabled() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let source_tree = build_tree(
            &repo,
            &[(
                "defs/context-only.josh",
                "# unique contextual cache test\n:$.={#missing}\n",
            )],
        );
        let transaction = test_transaction(&repo);
        let reader = tree::read_tree(&transaction, transaction.odb(), source_tree).unwrap();
        let blob = tree::get_path_entry_at(
            &transaction,
            transaction.odb(),
            &reader,
            Path::new("defs/context-only.josh"),
        )
        .unwrap()
        .unwrap()
        .oid;
        assert!(transaction.memo().workspaces.get(&blob).is_none());
        assert!(
            transaction
                .memo()
                .contextual_workspaces
                .get(&(blob, source_tree, None))
                .is_none()
        );

        let resolver = FixedResolver(build_tree(&repo, &[("selected", "baseline")]));
        let parser = |spec: &str| josh_filter::parse_with_resolver(spec, &resolver);
        let error = resolve_repository_filters(
            &transaction,
            Filter::new().stored("defs/context-only"),
            write_commit(&repo, source_tree, &[], "source"),
            &parser,
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("defs/context-only.josh"));
        assert!(error.contains("undefined revision variable `missing`"));
        assert!(transaction.memo().workspaces.get(&blob).is_none());
        assert!(
            transaction
                .memo()
                .contextual_workspaces
                .get(&(blob, source_tree, None))
                .is_none()
        );
    }

    #[test]
    fn contextual_bindings_change_filters_without_changing_static_behavior() {
        if !experimental_features_enabled() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let source_tree = build_tree(
            &repo,
            &[
                ("defs/context.josh", ":$.={#baseline}\n"),
                ("defs/static.josh", ":/source\n"),
                ("source/value", "source"),
            ],
        );
        let first_tree = build_tree(&repo, &[("selected", "first")]);
        let second_tree = build_tree(&repo, &[("selected", "second")]);
        let transaction = test_transaction(&repo);
        let outer = Filter::new().stored("defs/context");

        let source_commit = write_commit(&repo, source_tree, &[], "source");
        let first_resolver = FixedResolver(first_tree);
        let first_parser = |spec: &str| josh_filter::parse_with_resolver(spec, &first_resolver);
        let first =
            resolve_repository_filters(&transaction, outer, source_commit, &first_parser).unwrap();
        let second_resolver = FixedResolver(second_tree);
        let second_parser = |spec: &str| josh_filter::parse_with_resolver(spec, &second_resolver);
        let second =
            resolve_repository_filters(&transaction, outer, source_commit, &second_parser).unwrap();
        assert_ne!(first, second);

        let static_filter = Filter::new().stored("defs/static");
        let strict =
            resolve_repository_filters(&transaction, static_filter, source_commit, &parse).unwrap();
        let reader = tree::read_tree(&transaction, transaction.odb(), source_tree).unwrap();
        let existing = get_stored(
            &transaction,
            transaction.odb(),
            source_tree,
            None,
            &reader,
            Path::new("defs/static"),
        )
        .unwrap();
        assert_eq!(strict, existing);
    }
    #[test]
    fn contextual_resolution_preserves_workspace_redirects() {
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let source_tree = build_tree(
            &repo,
            &[
                ("old/workspace.josh", ":workspace=new\n"),
                ("new/workspace.josh", ":/data\n"),
                ("data/value", "selected"),
            ],
        );
        let transaction = test_transaction(&repo);

        let resolved = resolve_repository_filters(
            &transaction,
            Filter::new().workspace("old"),
            write_commit(&repo, source_tree, &[], "source"),
            &parse,
        )
        .unwrap();
        assert!(!needs_repository_resolution(resolved));
        let rendered = pretty(resolved, 0);
        assert!(rendered.contains("new"), "{rendered}");
        assert!(rendered.contains("workspace.josh"), "{rendered}");
    }

    #[test]
    fn contextual_resolution_recurses_into_starlark_output() {
        if !experimental_features_enabled() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(td.path()).unwrap();
        let baseline_tree = build_tree(&repo, &[("selected", "baseline")]);
        let source_tree = build_tree(
            &repo,
            &[
                ("defs/generated.josh", ":$.={#baseline}\n"),
                (
                    "scripts/generated.star",
                    "filter = filter.stored(\"defs/generated\")\n",
                ),
            ],
        );
        let transaction = test_transaction(&repo);
        let resolver = FixedResolver(baseline_tree);
        let parser = |spec: &str| josh_filter::parse_with_resolver(spec, &resolver);
        let filter = to_filter(Op::Starlark(
            PathBuf::from("scripts/generated"),
            Filter::new(),
        ));

        let resolved = resolve_repository_filters(
            &transaction,
            filter,
            write_commit(&repo, source_tree, &[], "source"),
            &parser,
        )
        .unwrap();
        assert!(!needs_repository_resolution(resolved));
        let rendered = pretty(resolved, 0);
        assert!(rendered.contains(&baseline_tree.to_string()), "{rendered}");
        assert!(rendered.contains("generated.star"), "{rendered}");
        assert!(rendered.contains("generated.josh"), "{rendered}");
    }
    #[test]
    fn oid_insert_predicate_traverses_filter_structure() {
        let oid = gix_hash::ObjectId::null(gix_hash::Kind::Sha1);
        let oid_insert = to_filter(Op::Insert(
            PathBuf::from("generated"),
            InsertContent::Oid(oid),
        ));
        let inline_insert = to_filter(Op::Insert(
            PathBuf::from("generated"),
            InsertContent::Inline("contents".to_string()),
        ));
        let nop = Filter::new();

        let matching = [
            ("direct", oid_insert),
            ("compose", to_filter(Op::Compose(vec![nop, oid_insert]))),
            ("chain", to_filter(Op::Chain(vec![nop, oid_insert]))),
            ("subtract left", to_filter(Op::Subtract(oid_insert, nop))),
            ("subtract right", to_filter(Op::Subtract(nop, oid_insert))),
            (
                "revision value",
                to_filter(Op::Rev(vec![(RevMatch::Default, oid_insert)])),
            ),
            (
                "Starlark child",
                to_filter(Op::Starlark(PathBuf::from("script"), oid_insert)),
            ),
            ("unapply child", to_filter(Op::Unapply(oid, oid_insert))),
        ];
        for (case, filter) in matching {
            assert!(contains_oid_insert(filter), "{case}");
        }

        for (case, filter) in [
            ("inline insertion", inline_insert),
            ("nonmatching leaf", nop),
        ] {
            assert!(!contains_oid_insert(filter), "{case}");
        }
    }

    #[test]
    fn repository_resolution_predicate_traverses_filter_structure() {
        let oid = gix_hash::ObjectId::null(gix_hash::Kind::Sha1);
        let nop = Filter::new();
        let workspace = to_filter(Op::Workspace(PathBuf::from("workspace")));
        let stored = to_filter(Op::Stored(PathBuf::from("defs/filter")));
        let starlark = to_filter(Op::Starlark(PathBuf::from("script"), nop));

        let matching = [
            ("direct workspace", workspace),
            ("direct stored", stored),
            ("direct Starlark", starlark),
            ("compose", to_filter(Op::Compose(vec![nop, stored]))),
            ("chain", to_filter(Op::Chain(vec![nop, workspace]))),
            ("subtract left", to_filter(Op::Subtract(stored, nop))),
            ("subtract right", to_filter(Op::Subtract(nop, workspace))),
            (
                "revision value",
                to_filter(Op::Rev(vec![(RevMatch::Default, nop)])),
            ),
            ("unapply child", to_filter(Op::Unapply(oid, workspace))),
        ];
        for (case, filter) in matching {
            assert!(needs_repository_resolution(filter), "{case}");
        }

        let inline_insert = to_filter(Op::Insert(
            PathBuf::from("generated"),
            InsertContent::Inline("contents".to_string()),
        ));
        for (case, filter) in [
            ("nonmatching leaf", nop),
            ("inline insertion", inline_insert),
        ] {
            assert!(!needs_repository_resolution(filter), "{case}");
        }
    }
}
