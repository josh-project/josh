use anyhow::{Context, anyhow};
use std::collections::BTreeMap;
use std::str::FromStr;

/// A named compose argument supplied as `NAME=REVSPEC`.
///
/// Argument values are currently Git single-revision expressions. The
/// `--arg` spelling leaves room for additional value types in the future.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentBinding {
    /// Name referenced by filter object expressions.
    pub name: String,
    /// Argument value resolved eagerly during plan construction.
    pub value: String,
}

fn validate_argument_binding(name: &str, value: &str) -> anyhow::Result<()> {
    let mut chars = name.chars();
    let valid_start = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    let valid_rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    anyhow::ensure!(
        valid_start && valid_rest,
        "invalid argument binding name `{name}`"
    );
    anyhow::ensure!(name != "input", "argument binding name `input` is reserved");
    anyhow::ensure!(!value.is_empty(), "argument binding `{name}` has no value");
    Ok(())
}

impl FromStr for ArgumentBinding {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (name, value) = value
            .split_once('=')
            .ok_or_else(|| anyhow!("argument binding must have the form NAME=VALUE"))?;
        validate_argument_binding(name, value)?;
        Ok(Self {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }
}

fn resolve_argument_bindings(
    transaction: &josh_core::cache::Transaction,
    bindings: &[ArgumentBinding],
) -> anyhow::Result<BTreeMap<String, gix_hash::ObjectId>> {
    let mut arguments = BTreeMap::new();
    for binding in bindings {
        validate_argument_binding(&binding.name, &binding.value)?;
        anyhow::ensure!(
            !arguments.contains_key(&binding.name),
            "duplicate argument binding `{}`",
            binding.name
        );
        let object_id = transaction
            .rev_parse(&binding.value)
            .with_context(|| {
                format!(
                    "failed to resolve argument binding `{}` from revspec `{}`",
                    binding.name, binding.value
                )
            })?
            .ok_or_else(|| {
                anyhow!(
                    "argument binding `{}` has invalid or missing revspec `{}`",
                    binding.name,
                    binding.value
                )
            })?;
        let commit_id = josh_core::objects::peel_to_commit(transaction.odb(), object_id)
            .with_context(|| {
                format!(
                    "argument binding `{}` revspec `{}` does not resolve to a commit",
                    binding.name, binding.value
                )
            })?;
        arguments.insert(binding.name.clone(), commit_id);
    }
    Ok(arguments)
}

/// Resolve, parse, and apply one compose input.
///
/// Returns the workspace tree OID and canonical filter tree name.
pub fn prepare_workspace(
    transaction: &josh_core::cache::Transaction,
    filter_spec: &str,
    input_ref: &str,
    bindings: &[ArgumentBinding],
) -> anyhow::Result<(gix_hash::ObjectId, String)> {
    let filter_spec = filter_spec.trim();
    let source_commit = josh_core::git::resolve_snapshot_input(transaction, input_ref)
        .with_context(|| format!("failed to resolve input ref: {input_ref:?}"))?;
    let arguments = resolve_argument_bindings(transaction, bindings)?;
    let resolver = josh_core::filter::RevisionObjectResolver::new(transaction, source_commit)
        .with_bindings(&arguments);
    let resolved = (|| {
        let parsed_filter = josh_filter::parse_with_resolver(filter_spec, &resolver)
            .with_context(|| format!("failed to parse filter: {filter_spec:?}"))?;
        let parser = |definition: &str| josh_filter::parse_with_resolver(definition, &resolver);
        josh_core::filter::resolve_repository_filters(
            transaction,
            parsed_filter,
            source_commit,
            &parser,
        )
        .context("failed to resolve repository-backed compose filters")
    })();
    let user_filter = match resolved {
        Ok(filter) => filter,
        Err(error) => {
            let Some(warning) = josh_core::filter::unresolved_revision_warning(&error) else {
                return Err(error);
            };
            eprintln!("Warning: {input_ref} ({source_commit}): {warning}");
            josh_core::filter::Filter::new().empty()
        }
    };
    let squash = josh_core::filter::Filter::new().squash();
    // Cache the user filter against the snapshot, not against the original history:
    // caching a chain on the original commit would require its ancestor hints.
    let snapshot = josh_core::filter_commit(transaction, squash, source_commit)
        .context("failed to squash compose input")?;
    let filtered_commit = josh_core::filter_commit(transaction, user_filter, snapshot)
        .context("failed to apply filter")?;
    let ws_tree = if filtered_commit.is_null() {
        josh_core::filter::tree::empty_id()
    } else {
        josh_core::objects::CommitData::read(transaction.odb(), filtered_commit)
            .context("filtered result is not a commit")?
            .tree_id()?
    };
    let safe_name = josh_core::filter::as_tree(transaction, squash.chain(user_filter))
        .context("failed to compute filter id")?
        .to_string();

    Ok((ws_tree, safe_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use josh_filter::{ObjectKind, ObjectResolver};
    use std::sync::Arc;

    fn oid(value: char) -> gix_hash::ObjectId {
        value.to_string().repeat(40).parse().unwrap()
    }

    fn signature() -> gix::actor::Signature {
        gix::actor::Signature {
            name: "compose".into(),
            email: "compose@example.com".into(),
            time: gix::date::Time {
                seconds: 0,
                offset: 0,
            },
        }
    }

    fn empty_tree(repo: &gix::Repository) -> gix_hash::ObjectId {
        gix::objs::Write::write(
            &repo.objects,
            &gix::objs::Tree {
                entries: Vec::new(),
            },
        )
        .unwrap()
    }

    fn build_tree(repo: &gix::Repository, files: &[(&str, &str)]) -> gix_hash::ObjectId {
        let mut builder = repo.edit_tree(empty_tree(repo)).unwrap();
        for (path, content) in files {
            let blob = josh_core::objects::write_blob(&repo.objects, content.as_bytes()).unwrap();
            builder
                .upsert(*path, gix::objs::tree::EntryKind::Blob, blob)
                .unwrap();
        }
        builder.write().unwrap().detach()
    }

    fn commit(
        repo: &gix::Repository,
        tree: gix_hash::ObjectId,
        parents: &[gix_hash::ObjectId],
    ) -> gix_hash::ObjectId {
        let signature = signature();
        josh_core::objects::write_commit(
            &repo.objects,
            tree,
            parents,
            &signature,
            &signature,
            "test",
        )
        .unwrap()
    }

    fn transaction(repo: &gix::Repository) -> josh_core::cache::Transaction {
        josh_core::cache::TransactionContext::new(
            repo.path(),
            Arc::new(josh_core::cache::CacheStack::new()),
        )
        .open()
        .unwrap()
    }

    fn write_branch(repo: &gix::Repository, name: &str, target: gix_hash::ObjectId) {
        let path = repo.path().join("refs/heads").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{target}\n")).unwrap();
    }

    fn write_tag(repo: &gix::Repository, name: &str, target: gix_hash::ObjectId) {
        let bytes = format!(
            "object {target}\ntype commit\ntag {name}\ntagger Compose <compose@example.com> 0 +0000\n\nannotated"
        );
        let tag =
            gix::objs::Write::write_buf(&repo.objects, gix::object::Kind::Tag, bytes.as_bytes())
                .unwrap();
        let path = repo.path().join("refs/tags").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{tag}\n")).unwrap();
    }
    #[test]
    fn binding_syntax_rejects_invalid_reserved_and_empty_values() {
        assert!("baseline=main".parse::<ArgumentBinding>().is_ok());
        for binding in [
            "missing-separator",
            "=main",
            "9baseline=main",
            "base.line=main",
            "input=main",
            "baseline=",
        ] {
            assert!(
                binding.parse::<ArgumentBinding>().is_err(),
                "{binding} should be rejected"
            );
        }
    }

    #[test]
    fn resolver_walks_merge_ancestry_and_projects_trees() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let root = commit(&repo, oid('a'), &[]);
        let first = commit(&repo, oid('b'), &[root]);
        let second = commit(&repo, oid('c'), &[root]);
        let merge = commit(&repo, oid('d'), &[first, second]);
        let transaction = transaction(&repo);
        let arguments = BTreeMap::from([("baseline".to_owned(), second)]);
        let resolver = josh_core::filter::RevisionObjectResolver::new(&transaction, merge)
            .with_bindings(&arguments);

        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "").unwrap(),
            Some(merge)
        );
        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "^").unwrap(),
            Some(first)
        );
        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "^1").unwrap(),
            Some(first)
        );
        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "^2").unwrap(),
            Some(second)
        );
        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "~2").unwrap(),
            Some(root)
        );
        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "^0").unwrap(),
            Some(merge)
        );
        assert_eq!(
            resolver.resolve(ObjectKind::Tree, "^2").unwrap(),
            Some(oid('c'))
        );
        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "baseline^").unwrap(),
            Some(root)
        );
        assert_eq!(resolver.resolve(ObjectKind::Commit, "unset").unwrap(), None);
        let error = resolver
            .resolve(ObjectKind::Commit, "^3")
            .unwrap_err()
            .to_string();
        assert!(error.contains("input"));
        assert!(error.contains(&merge.to_string()));
    }

    #[test]
    fn resolver_reads_ephemeral_input_parents_from_transaction_odb() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let head = commit(&repo, oid('a'), &[]);
        let transaction = transaction(&repo);
        let signature = signature();
        let snapshot = josh_core::objects::write_commit(
            transaction.odb(),
            oid('b'),
            &[head],
            &signature,
            &signature,
            "snapshot",
        )
        .unwrap();
        assert_eq!(transaction.rev_parse(&snapshot.to_string()).unwrap(), None);

        let resolver = josh_core::filter::RevisionObjectResolver::new(&transaction, snapshot);
        assert_eq!(
            resolver.resolve(ObjectKind::Commit, "^").unwrap(),
            Some(head)
        );
    }

    #[test]
    fn arguments_resolve_full_revspecs_and_reject_duplicates_or_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let root = commit(&repo, oid('a'), &[]);
        let tip = commit(&repo, oid('b'), &[root]);
        write_branch(&repo, "main", tip);
        let transaction = transaction(&repo);
        write_tag(&repo, "v1", tip);

        let resolved =
            resolve_argument_bindings(&transaction, &["baseline=main~1".parse().unwrap()]).unwrap();
        assert_eq!(resolved["baseline"], root);

        let tagged =
            resolve_argument_bindings(&transaction, &["tagged=v1".parse().unwrap()]).unwrap();
        assert_eq!(tagged["tagged"], tip);

        let duplicate = resolve_argument_bindings(
            &transaction,
            &[
                "baseline=main".parse().unwrap(),
                "baseline=main~1".parse().unwrap(),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(duplicate.contains("duplicate argument binding"));

        for revspec in ["missing", "main..main"] {
            let error = resolve_argument_bindings(
                &transaction,
                &[format!("baseline={revspec}").parse().unwrap()],
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(revspec));
        }
    }
    #[test]
    fn preparation_empties_the_whole_unresolvable_view() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let source_tree = build_tree(
            &repo,
            &[
                ("sibling", "otherwise selected"),
                ("defs/context.josh", ":$.={#^}\n"),
                ("ws/workspace.josh", ":$.={#^}\n"),
            ],
        );
        let root = commit(&repo, source_tree, &[]);
        let transaction = transaction(&repo);
        let child = commit(&repo, source_tree, &[root]);
        for (input, spec) in [
            (root, ":$.={#^}"),
            (child, ":$.={#^2}"),
            (root, ":$.={#missing}"),
            (root, ":$.={#missing|#^}"),
            (root, ":[::sibling,:+defs/context]"),
            (root, ":exclude[:workspace=ws]"),
            (root, ":exclude[:+defs/context]"),
            (root, ":subtract[:/,:+defs/context]"),
            (root, ":+defs/context:$revived=\"must not appear\""),
            (root, ":rev(=={@^}::sibling)"),
        ] {
            for _ in 0..2 {
                let (tree, _) =
                    prepare_workspace(&transaction, spec, &input.to_string(), &[]).unwrap();
                assert_eq!(tree, josh_core::filter::tree::empty_id(), "{spec}");
            }
        }
        assert!(prepare_workspace(&transaction, ":[", &root.to_string(), &[]).is_err());
        let graph_tree = crate::load_plan(
            &transaction,
            ":exclude[:workspace=ws]",
            &root.to_string(),
            &[],
        )
        .map(|graph| graph.root().ws_tree);
        if josh_filter::experimental_features_enabled() {
            assert_eq!(graph_tree.unwrap(), josh_core::filter::tree::empty_id());
        } else {
            assert_eq!(
                graph_tree.unwrap_err().to_string(),
                "josh compose graph requires JOSH_EXPERIMENTAL_FEATURES=1"
            );
        }
    }

    #[test]
    fn preparation_resolves_revision_branches_before_squashing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let definition = ":rev(=={@}:/selected,_:/fallback)\n";
        let source_tree = build_tree(
            &repo,
            &[
                ("selected/value", "selected"),
                ("fallback/value", "fallback"),
                ("defs/pick.josh", definition),
                ("defs/nested.josh", ":+defs/pick\n"),
                ("ws/workspace.josh", ":+defs/nested\n"),
                (
                    "scripts/pick.star",
                    "filter = filter.stored(\"defs/pick\")\n",
                ),
            ],
        );
        let root = commit(&repo, source_tree, &[]);
        let first = commit(&repo, source_tree, &[root]);
        let second_tree = build_tree(
            &repo,
            &[("selected/value", "second"), ("fallback/value", "fallback")],
        );
        let second = commit(&repo, second_tree, &[root]);
        let merge = commit(&repo, source_tree, &[first, second]);
        let descendant = commit(&repo, source_tree, &[merge]);
        let transaction = transaction(&repo);
        let experimental_specs: &[&str] = if josh_filter::experimental_features_enabled() {
            &[
                ":!scripts/pick[:empty]",
                ":#capture[:rev(=={@}:/selected,_:/fallback)]:#/capture",
            ]
        } else {
            &[]
        };

        for input in [root, first, merge] {
            for spec in [
                ":rev(=={@}:/selected,_:/fallback)",
                ":rev(=={@baseline|@}:/selected,_:/fallback)",
                ":/selected:rev(=={@}::value,_:empty)",
                ":+defs/pick",
                ":+defs/nested",
                ":workspace=ws",
            ]
            .into_iter()
            .chain(experimental_specs.iter().copied())
            {
                let (tree, _) =
                    prepare_workspace(&transaction, spec, &input.to_string(), &[]).unwrap();
                assert_eq!(
                    josh_core::filter::tree::get_blob(
                        &transaction,
                        transaction.odb(),
                        tree,
                        std::path::Path::new("value"),
                    ),
                    "selected",
                    "{spec} at {input}"
                );
            }
        }

        for (input, spec, target, expected) in [
            (
                merge,
                ":rev(=={@target}:/selected,_:/fallback)",
                merge,
                "selected",
            ),
            (
                merge,
                ":rev(=={@target}:/selected,_:/fallback)",
                first,
                "fallback",
            ),
            (
                merge,
                ":rev(<{@target}:/selected,_:/fallback)",
                descendant,
                "selected",
            ),
            (
                merge,
                ":rev(<{@target}:/selected,_:/fallback)",
                merge,
                "fallback",
            ),
            (
                merge,
                ":rev(<={@target}:/selected,_:/fallback)",
                merge,
                "selected",
            ),
            (
                second,
                ":rev(=={@target^2}:/selected,_:/fallback)",
                merge,
                "second",
            ),
            (
                root,
                ":rev(=={@target~2}:/selected,_:/fallback)",
                merge,
                "selected",
            ),
        ] {
            let (tree, filter_id) = prepare_workspace(
                &transaction,
                spec,
                &input.to_string(),
                &[format!("target={target}").parse().unwrap()],
            )
            .unwrap();
            assert_eq!(tree, build_tree(&repo, &[("value", expected)]), "{spec}");
            let concrete = if expected == "fallback" {
                ":/fallback"
            } else {
                ":/selected"
            };
            let (_, concrete_id) =
                prepare_workspace(&transaction, concrete, &input.to_string(), &[]).unwrap();
            assert_eq!(filter_id, concrete_id, "{spec}");
        }

        let graph_tree = crate::load_plan(
            &transaction,
            ":rev(=={@}:/selected,_:/fallback)",
            &merge.to_string(),
            &[],
        )
        .map(|graph| graph.root().ws_tree);
        if josh_filter::experimental_features_enabled() {
            assert_eq!(
                graph_tree.unwrap(),
                build_tree(&repo, &[("value", "selected")])
            );
        } else {
            assert_eq!(
                graph_tree.unwrap_err().to_string(),
                "josh compose graph requires JOSH_EXPERIMENTAL_FEATURES=1"
            );
        }
    }

    #[test]
    fn preparation_keeps_original_revision_context_through_intermediate_definitions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let source_tree = build_tree(
            &repo,
            &[
                ("selected/value", "original"),
                ("defs/pick.josh", ":/wrong\n"),
            ],
        );
        let parent = commit(&repo, source_tree, &[]);
        let input = commit(&repo, source_tree, &[parent]);
        let definition = ":rev(=={@}:$.={#}:/selected,_:empty)\n";
        let replacement_tree = build_tree(
            &repo,
            &[
                ("selected/value", "intermediate"),
                ("defs/pick.josh", definition),
            ],
        );
        let transaction = transaction(&repo);
        let (tree, _) = prepare_workspace(
            &transaction,
            &format!(":$.={replacement_tree}:+defs/pick"),
            &input.to_string(),
            &[],
        )
        .unwrap();
        assert_eq!(
            tree,
            build_tree(
                &repo,
                &[("value", "original"), ("defs/pick.josh", definition)],
            )
        );
    }

    #[test]
    fn preparation_does_not_walk_original_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let source_tree = build_tree(&repo, &[("selected/value", "selected")]);
        let input = commit(&repo, source_tree, &[oid('f')]);
        let transaction = transaction(&repo);
        let (tree, _) = prepare_workspace(
            &transaction,
            ":rev(=={@}:/selected,_:empty)",
            &input.to_string(),
            &[],
        )
        .unwrap();
        assert_eq!(tree, build_tree(&repo, &[("value", "selected")]));
    }

    #[test]
    fn preparation_resolves_outer_and_stored_expressions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        let parent_tree = build_tree(&repo, &[("selected", "parent")]);
        let parent = commit(&repo, parent_tree, &[]);
        let input_tree = build_tree(
            &repo,
            &[
                ("selected", "current"),
                ("defs/context.josh", ":$.={#baseline|#^}\n"),
            ],
        );
        let input = commit(&repo, input_tree, &[parent]);
        let other_tree = build_tree(&repo, &[("selected", "other")]);
        let other = commit(&repo, other_tree, &[]);
        let transaction = transaction(&repo);

        let (outer_default, _) =
            prepare_workspace(&transaction, ":$.={#baseline|#^}", &input.to_string(), &[]).unwrap();
        assert_eq!(outer_default, parent_tree);
        let (outer_explicit, _) = prepare_workspace(
            &transaction,
            ":$.={#baseline|#^}",
            &input.to_string(),
            &[format!("baseline={other}").parse().unwrap()],
        )
        .unwrap();
        assert_eq!(outer_explicit, other_tree);

        let (stored_default, _) =
            prepare_workspace(&transaction, ":+defs/context", &input.to_string(), &[]).unwrap();
        assert_eq!(
            josh_core::filter::tree::get_blob(
                &transaction,
                transaction.odb(),
                stored_default,
                std::path::Path::new("selected"),
            ),
            "parent"
        );
        assert_eq!(
            josh_core::filter::tree::get_blob(
                &transaction,
                transaction.odb(),
                stored_default,
                std::path::Path::new("defs/context.josh"),
            ),
            ":$.={#baseline|#^}\n"
        );
    }
}
