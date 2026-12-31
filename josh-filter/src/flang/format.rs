use super::parse::{self, Grammar, Rule};
use crate::filter::MESSAGE_MATCH_ALL_REGEX;
use crate::filter::{reachable_roots, sequence_number};
use crate::opt;
use crate::persist::{to_filter, to_op, to_ops};
use crate::{Filter, InsertContent, Op, RevMatch};
use pest::Parser;
use pest::iterators::Pair;
use std::collections::{HashMap, HashSet};

/// Simplify and format workspace source without resolving revision expressions.
/// Leading comments are retained, and the result ends with a newline.
/// At indent zero, top-level compositions are written as workspace entries;
/// nonzero indentation retains their explicit outer compose.
pub fn format_workspace(source: &str, indent: usize) -> anyhow::Result<String> {
    let workspace = Grammar::parse(Rule::workspace_file, source)?
        .next()
        .unwrap();
    let comments = workspace
        .clone()
        .into_inner()
        .find(|pair| pair.as_rule() == Rule::workspace_comments)
        .map(|pair| pair.as_str())
        .unwrap_or("");
    let mut symbols = Symbols::new(workspace.clone())?;
    let formatted = if workspace
        .clone()
        .into_inner()
        .flatten()
        .any(|pair| pair.as_rule() == Rule::object_expr)
    {
        let lowered = symbols.lower(workspace)?;
        symbols.restore(&as_file(parse::parse(&lowered)?, indent))?
    } else {
        as_file(parse::parse(source)?, indent)
    };
    let mut output = String::with_capacity(comments.len() + formatted.len() + 1);
    output.push_str(comments);
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(&formatted);
    Ok(output)
}

/// Pretty print the filter on multiple lines with initial indentation level.
/// Nested filters will be indented with additional 4 spaces per nesting level.
pub fn pretty(filter: Filter, indent: usize) -> String {
    // Pretty printing is display-only and off any hot path, so collapse the filter as far as
    // possible with `minimize` (which flattens fully, unlike the general `optimize`).
    let filter = opt::simplify(opt::minimize(filter));

    if let Op::Compose(filters) = to_op(filter)
        && indent == 0
    {
        let i = format!("\n{}", " ".repeat(indent));
        return filters
            .iter()
            .map(|x| pretty_op(&to_op(*x), indent + 4, true))
            .collect::<Vec<_>>()
            .join(&i);
    }
    pretty_op(&to_op(filter), indent, true)
}

/// Pretty print the filter for writing to a file or blob.
/// This ensures the output always ends with a newline, which is required for files.
pub fn as_file(filter: Filter, indent: usize) -> String {
    let mut content = pretty(filter, indent);
    // Ensure the content ends with a newline
    if !content.ends_with('\n') {
        content.push('\n');
    }
    content
}

fn quote_path(path: &std::path::Path) -> String {
    let path = path.to_string_lossy();
    if std::path::MAIN_SEPARATOR == '\\' && path.contains('\\') {
        parse::quote_if(&path.replace('\\', "/"))
    } else {
        parse::quote_if(&path)
    }
}

fn pretty_op(op: &Op, indent: usize, compose: bool) -> String {
    let ff = |filters: &Vec<_>, n, ind| {
        let ind2 = std::cmp::max(ind, 4);
        let i = format!("\n{}", " ".repeat(ind2));
        let joined = filters
            .iter()
            .map(|x| pretty_op(&to_op(*x), ind + 4, true))
            .collect::<Vec<_>>()
            .join(&i);

        format!(
            ":{}[{}{}{}]",
            n,
            i,
            joined,
            &format!("\n{}", " ".repeat(ind2 - 4))
        )
    };
    match op {
        Op::Compose(filters) => ff(filters, "", indent),
        Op::Subtract(af, bf) => ff(&vec![*af, *bf], "subtract", indent + 4),
        Op::Exclude(bf) => match to_op(*bf) {
            Op::Compose(filters) => ff(&filters, "exclude", indent),
            b => format!(":exclude[{}]", pretty_op(&b, indent, false)),
        },
        Op::Select(bf) => match to_op(*bf) {
            Op::Compose(filters) => ff(&filters, "select", indent),
            b => format!(":select[{}]", pretty_op(&b, indent, false)),
        },
        Op::Pin(filter) => match to_op(*filter) {
            Op::Compose(filters) => ff(&filters, "pin", indent),
            b => format!(":pin[{}]", pretty_op(&b, indent, false)),
        },
        Op::Chain(filters) => {
            if filters.is_empty() {
                return ":/".to_string();
            }
            if filters.len() == 1 {
                return pretty_op(&to_op(filters[0]), indent, compose);
            }
            // Check for special case: Subdir + Prefix that cancel
            match &to_ops(filters)[..] {
                [Op::Subdir(p1), Op::Prefix(p2)] if p1 == p2 => {
                    return format!("::{}/", quote_path(p1));
                }
                [a @ .., Op::Prefix(p)] if compose => {
                    return format!(
                        "{} = {}",
                        quote_path(p),
                        pretty_op(
                            &Op::Chain(a.iter().map(|x| to_filter(x.clone())).collect()),
                            indent,
                            false
                        )
                    );
                }
                _ => {}
            }
            // General case: concatenate all filters
            filters
                .iter()
                .map(|f| pretty_op(&to_op(*f), indent, false))
                .collect::<Vec<_>>()
                .join("")
        }
        Op::RegexReplace(replacements) => {
            let v = replacements
                .iter()
                .map(|(regex, r)| {
                    format!(
                        "{}{}:{}",
                        " ".repeat(indent),
                        parse::quote(&regex.to_string()),
                        parse::quote(r)
                    )
                })
                .collect::<Vec<_>>();
            format!(":replace(\n{}\n)", v.join("\n"))
        }
        Op::Meta(meta, filter) => {
            let ind2 = std::cmp::max(indent, 4);
            let mut meta_parts: Vec<_> = meta
                .iter()
                .map(|(k, v)| format!("{}{}={}", " ".repeat(ind2), k, parse::quote(v)))
                .collect();
            meta_parts.sort();
            let meta_str = meta_parts.join("\n");

            if let Op::Compose(filters) = to_op(*filter) {
                ff(&filters, &format!("~(\n{}\n)", meta_str), indent)
            } else {
                ff(&vec![*filter], &format!("~(\n{}\n)", meta_str), indent)
            }
        }
        _ => spec_op(op),
    }
}

/// Compact, single line string representation of a filter so that `parse(spec(F)) == F`
/// Note that this is will not be the best human readable representation. For that see `pretty(...)`
pub fn spec(filter: Filter) -> String {
    if filter == sequence_number() {
        return "sequence_number".to_string();
    }
    if filter == reachable_roots() {
        return "reachable_roots".to_string();
    }
    let filter = opt::simplify(filter);
    spec_op(&to_op(filter))
}

fn spec_op(op: &Op) -> String {
    match op {
        Op::Compose(filters) => {
            format!(
                ":[{}]",
                filters
                    .iter()
                    .map(|x| spec(*x))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        Op::Subtract(a, b) => {
            format!(":subtract[{},{}]", spec(*a), spec(*b))
        }
        Op::Exclude(b) => {
            format!(":exclude[{}]", spec(*b))
        }
        Op::Select(b) => {
            format!(":select[{}]", spec(*b))
        }
        Op::Pin(filter) => {
            format!(":pin[{}]", spec(*filter))
        }
        Op::Rev(filters) => {
            // No sorting - preserve order for first-match semantics
            let v = filters
                .iter()
                .map(|(match_op, filter)| {
                    let match_str = match match_op {
                        RevMatch::AncestorStrict(oid) => format!("<{}", oid),
                        RevMatch::AncestorInclusive(oid) => format!("<={}", oid),
                        RevMatch::Equal(oid) => format!("=={}", oid),
                        RevMatch::Default => "_".to_string(),
                    };
                    format!("{}{}", match_str, spec(*filter))
                })
                .collect::<Vec<_>>();
            format!(":rev({})", v.join(","))
        }
        Op::Workspace(path) => {
            format!(":workspace={}", quote_path(path))
        }
        Op::Stored(path) => {
            format!(":+{}", quote_path(path))
        }
        Op::Starlark(path, sub) => {
            format!(":!{}[{}]", quote_path(path), spec(*sub))
        }
        Op::TreeId(path, sub) => {
            format!(":#{}[{}]", quote_path(path), spec(*sub))
        }
        Op::ObjectDeref(path) => format!(":#{}", quote_path(path)),
        Op::ObjectRef(path) => format!(":&{}", quote_path(path)),
        Op::RegexReplace(replacements) => {
            let v = replacements
                .iter()
                .map(|(regex, r)| {
                    format!("{}:{}", parse::quote(&regex.to_string()), parse::quote(r))
                })
                .collect::<Vec<_>>();
            format!(":replace({})", v.join(","))
        }

        Op::Chain(filters) => {
            if filters.is_empty() {
                return ":/".to_string();
            }
            if filters.len() == 2 {
                match (to_op(filters[0]), to_op(filters[1])) {
                    (Op::Subdir(p1), Op::Prefix(p2)) if p1 == p2 => {
                        return format!("::{}/", quote_path(&p1));
                    }
                    _ => {}
                }
            }
            filters
                .iter()
                .map(|f| spec_op(&to_op(*f)))
                .collect::<Vec<_>>()
                .join("")
        }

        Op::Nop => ":/".to_string(),
        Op::Empty => ":empty".to_string(),
        Op::Paths => ":PATHS".to_string(),
        Op::Invert => ":INVERT".to_string(),
        Op::Index => ":INDEX".to_string(),
        Op::Fold => ":FOLD".to_string(),
        Op::Squash => ":SQUASH".to_string(),
        Op::Export => ":export".to_string(),
        Op::Subdir(path) => format!(":/{}", quote_path(path)),
        Op::Insert(path, content) => {
            let p = quote_path(path);
            match content {
                InsertContent::Inline(s) => format!(":${}={}", p, parse::quote(s)),
                InsertContent::Oid(oid) => format!(":${}={}", p, oid),
            }
        }
        Op::File(dest_path, source_path) => {
            if source_path == dest_path {
                format!("::{}", quote_path(dest_path))
            } else {
                format!("::{}={}", quote_path(dest_path), quote_path(source_path))
            }
        }
        Op::Prune => ":prune=trivial-merge".to_string(),
        Op::Prefix(path) => format!(":prefix={}", quote_path(path)),
        Op::Pattern(glob) => format!("::{}", parse::quote_if(glob.as_str())),
        Op::Author(author, email) => {
            format!(":author={};{}", parse::quote(author), parse::quote(email))
        }
        Op::Committer(author, email) => {
            format!(
                ":committer={};{}",
                parse::quote(author),
                parse::quote(email)
            )
        }
        Op::Message(m, r) if r.as_str() == MESSAGE_MATCH_ALL_REGEX.as_str() => {
            format!(":{}", parse::quote(m))
        }
        Op::Message(m, r) => {
            format!(":{};{}", parse::quote(m), parse::quote(r.as_str()))
        }
        Op::Unapply(r, filter) => {
            format!(":unapply({}{})", r, spec(*filter))
        }
        Op::Hook(hook) => {
            format!(":hook={}", parse::quote(hook))
        }
        Op::Downstack(r) => format!(":_={}", r),
        Op::Meta(meta, filter) => {
            let mut meta_parts = meta
                .iter()
                .map(|(k, v)| format!("{}={}", k, parse::quote(v)))
                .collect::<Vec<_>>();
            meta_parts.sort();
            format!(":~({})[{}]", meta_parts.join(","), spec(*filter))
        }
    }
}

/// The optimizer only compares object IDs; it never looks them up. Intern symbolic
/// operands as distinct IDs outside the source's literal IDs, then restore only
/// object-value tokens, never matching text in strings, paths, or comments.
#[derive(Default)]
struct Symbols<'a> {
    used_oids: HashSet<gix_hash::ObjectId>,
    expressions: HashMap<&'a str, gix_hash::ObjectId>,
    sources: HashMap<gix_hash::ObjectId, &'a str>,
    next_oid: u64,
}

impl<'a> Symbols<'a> {
    fn new(workspace: Pair<'a, Rule>) -> anyhow::Result<Self> {
        let mut symbols = Self::default();
        for pair in workspace.into_inner().flatten() {
            if pair.as_rule() == Rule::object_oid {
                symbols.used_oids.insert(pair.as_str().parse()?);
            }
        }
        Ok(symbols)
    }

    fn intern(&mut self, expression: &'a str) -> gix_hash::ObjectId {
        if let Some(oid) = self.expressions.get(expression) {
            return *oid;
        }
        let oid = loop {
            self.next_oid += 1;
            let mut bytes = [0; 20];
            bytes[12..].copy_from_slice(&self.next_oid.to_be_bytes());
            let oid = gix_hash::ObjectId::from_bytes_or_panic(&bytes);
            if self.used_oids.insert(oid) {
                break oid;
            }
        };
        self.expressions.insert(expression, oid);
        self.sources.insert(oid, expression);
        oid
    }

    fn lower(&mut self, pair: Pair<'a, Rule>) -> anyhow::Result<String> {
        rewrite(pair, &mut |pair| match pair.as_rule() {
            Rule::object_expr => Ok(Some(self.intern(pair.as_str()).to_string())),
            Rule::filter_squash
                if pair.clone().into_inner().any(|child| {
                    child.as_rule() == Rule::rev
                        && child
                            .into_inner()
                            .flatten()
                            .any(|value| value.as_rule() == Rule::object_expr)
                }) =>
            {
                // Squash is last-wins after resolution; Rev is first-match. Reverse
                // the arms so expressions that later alias retain their precedence.
                let mut source = String::from(":rev(");
                let mut children = pair.clone().into_inner();
                while let Some(filter) = children.next_back() {
                    let revision = children.next_back().unwrap();
                    source.push_str("==");
                    source.push_str(&self.lower(revision)?);
                    source.push_str(&self.lower(filter)?);
                    source.push(',');
                }
                source.push_str("_:SQUASH)");
                Ok(Some(source))
            }
            _ => Ok(None),
        })
    }

    fn restore(&self, source: &str) -> anyhow::Result<String> {
        let workspace = Grammar::parse(Rule::workspace_file, source)?
            .next()
            .unwrap();
        rewrite(workspace, &mut |pair| {
            if pair.as_rule() == Rule::object_oid {
                let oid: gix_hash::ObjectId = pair.as_str().parse()?;
                Ok(self.sources.get(&oid).map(|source| (*source).to_owned()))
            } else {
                Ok(None)
            }
        })
    }
}

fn rewrite<'a>(
    pair: Pair<'a, Rule>,
    replace: &mut impl FnMut(&Pair<'a, Rule>) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<String> {
    fn append<'a>(
        pair: Pair<'a, Rule>,
        output: &mut String,
        replace: &mut impl FnMut(&Pair<'a, Rule>) -> anyhow::Result<Option<String>>,
    ) -> anyhow::Result<()> {
        if let Some(replacement) = replace(&pair)? {
            output.push_str(&replacement);
            return Ok(());
        }
        let span = pair.as_span();
        let source = span.get_input();
        let mut cursor = span.start();
        for child in pair.into_inner() {
            let child_span = child.as_span();
            output.push_str(&source[cursor..child_span.start()]);
            append(child, output, replace)?;
            cursor = child_span.end();
        }
        output.push_str(&source[cursor..span.end()]);
        Ok(())
    }

    let mut output = String::with_capacity(pair.as_str().len());
    append(pair, &mut output, replace)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    fn check(source: &str, expected: &str) {
        let formatted = format_workspace(source, 0).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(format_workspace(&formatted, 0).unwrap(), formatted);
    }

    #[test]
    fn inline_compositions_retain_their_outer_group() {
        for (source, entries) in [
            (":[:/a,:/b]", [":/a", ":/b"]),
            (
                ":[left=:$.={#first},right=:$.={#second}]",
                ["left = :$.={#first}", "right = :$.={#second}"],
            ),
        ] {
            let source = format!("# Comment\n{source}");
            let file = format!("# Comment\n{}\n{}\n", entries[0], entries[1]);
            let inline = format!("# Comment\n:[\n    {}\n    {}\n]\n", entries[0], entries[1]);
            assert_eq!(format_workspace(&source, 0).unwrap(), file);
            assert_eq!(format_workspace(&source, 4).unwrap(), inline);
            assert_eq!(format_workspace(&inline, 4).unwrap(), inline);
        }
    }

    #[test]
    fn simplifies_mappings_and_preserves_comments() {
        check(
            "# Shared subdirectories\na/subsub1=:/sub1/subsub1,a/subsub2=:/sub1/subsub2",
            indoc! {"
                # Shared subdirectories
                a = :/sub1:[
                    ::subsub1/
                    ::subsub2/
                ]
            "},
        );
    }

    #[test]
    fn simplifies_around_symbolic_operands_without_a_resolver() {
        check(
            "# Keep {#baseline} symbolic\n\n:$.={#baseline|#^2~3}:/src:/nested",
            "# Keep {#baseline} symbolic\n\n:$.={#baseline|#^2~3}:/src/nested\n",
        );
        check(
            ":rev(=={@target^2}:/src:/nested,_:/fallback)",
            ":rev(=={@target^2}:/src/nested,_:/fallback)\n",
        );
        check(
            ":[ :$.={#baseline}:/a:/b, :$.={#baseline}:/a/b ]",
            ":$.={#baseline}:/a/b\n",
        );
    }

    #[test]
    fn object_symbols_do_not_replace_literal_ids_or_quoted_text() {
        check(
            ":$.=0000000000000000000000000000000000000001:$.={#baseline}:\"0000000000000000000000000000000000000002 {#baseline}\"",
            ":$.=0000000000000000000000000000000000000001:$.={#baseline}:\"0000000000000000000000000000000000000002 {#baseline}\"\n",
        );
        check(":$.={#first}:$.={#second}", ":$.={#first}:$.={#second}\n");
    }

    #[test]
    fn lowers_symbolic_squash_to_revision_filters() {
        check(
            ":squash({@first}:/a:/b,{@second}:/c:/d)",
            ":rev(=={@second}:/c/d,=={@first}:/a/b,_:SQUASH)\n",
        );
        check(
            ":squash({@first}:squash({@second}:$.={#tree}:/a:/b))",
            ":rev(=={@first}:rev(=={@second}:$.={#tree}:/a/b,_:SQUASH),_:SQUASH)\n",
        );
        check(
            ":squash({@first}:/a,{@first}:/b)",
            ":rev(=={@first}:/b,=={@first}:/a,_:SQUASH)\n",
        );
    }

    #[test]
    fn mixed_literal_and_symbolic_squash_preserves_precedence() {
        check(
            ":squash(1111111111111111111111111111111111111111:/a,{@first}:/b)",
            ":rev(=={@first}:/b,==1111111111111111111111111111111111111111:/a,_:SQUASH)\n",
        );
        check(
            ":squash({@first}:/a,1111111111111111111111111111111111111111:/b)",
            ":rev(==1111111111111111111111111111111111111111:/b,=={@first}:/a,_:SQUASH)\n",
        );
    }

    #[test]
    fn all_revision_positions_keep_expressions() {
        if !crate::experimental_features_enabled() {
            return;
        }
        check(
            ":unapply({@base}:$.={#tree}:/a:/b):_={@base|@^}",
            ":unapply({@base}:$.={#tree}:/a/b):_={@base|@^}\n",
        );
    }

    #[test]
    fn symbolic_squash_retains_last_wins_when_revisions_alias() {
        if !crate::experimental_features_enabled() {
            return;
        }
        struct AliasedRevisions;
        impl parse::ObjectResolver for AliasedRevisions {
            fn resolve(
                &self,
                _: parse::ObjectKind,
                _: &str,
            ) -> anyhow::Result<Option<gix_hash::ObjectId>> {
                Ok(Some("1111111111111111111111111111111111111111".parse()?))
            }
        }
        for source in [
            ":squash({@first}:/a:/b,{@second}:/c:/d)",
            ":squash({@first}:/a,{@first}:/b)",
            ":squash(1111111111111111111111111111111111111111:/a,{@first}:/b)",
            ":squash({@first}:/a,1111111111111111111111111111111111111111:/b)",
        ] {
            let formatted = format_workspace(source, 0).unwrap();
            let original = parse::parse_with_resolver(source, &AliasedRevisions).unwrap();
            let lowered = parse::parse_with_resolver(&formatted, &AliasedRevisions).unwrap();
            let (crate::Op::Rev(expected), crate::Op::Rev(actual)) = (
                crate::persist::to_op(original),
                crate::persist::to_op(lowered),
            ) else {
                panic!("expected revision filters");
            };
            // Every equality arm selects the same commit, so its first match wins.
            assert_eq!(actual.first(), expected.first(), "{source}");
            assert_eq!(actual.last(), expected.last(), "{source}");
        }
    }

    #[test]
    fn composed_paths_use_portable_separators() {
        check(":prefix=child:prefix=parent", ":prefix=parent/child\n");
        check(
            ":/src:/nested:prefix=dest:prefix=outer",
            "outer/dest = :/src/nested\n",
        );
        check(":/a:/b:prefix=b:prefix=a", "::a/b/\n");
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslashes_in_paths_are_preserved() {
        check(r#":/"a\\b""#, ":/\"a\\\\b\"\n");
    }

    #[test]
    fn empty_comments_only_and_crlf() {
        check("", ":empty\n");
        check("# Comment only", "# Comment only\n:empty\n");
        check(
            "# First\r\n# Second\r\n:/a:/b\r\n",
            "# First\r\n# Second\r\n:/a/b\n",
        );
    }

    #[test]
    fn rejects_invalid_filters_and_incomplete_syntax() {
        for source in [
            "x = :[",
            "x = :$.={#base|}",
            "x = :/src\ngarbage",
            "x = :/src]",
            ":not-a-filter",
        ] {
            assert!(format_workspace(source, 0).is_err(), "{source}");
        }
    }
}
