#![warn(unused_extern_crates)]

#[macro_export]
macro_rules! some_or {
    ($e:expr, $b:block) => {
        if let Some(x) = $e { x } else { $b }
    };
}

#[macro_export]
macro_rules! ok_or {
    ($e:expr, $b:block) => {
        if let Ok(x) = $e { x } else { $b }
    };
}

pub mod cache;
pub mod filter;
pub mod git;
pub mod history;
pub mod housekeeping;
pub mod trailers;

pub mod objects {
    pub use josh_gix_ext::*;
}
pub use josh_memodb as memodb;

/// Determine the josh version number with the following precedence:
///
/// 1. If in a git checkout, and `git` binary is present, use the
///    commit ID or nearest tag.
/// 2. If not in a git checkout, use the value of the `JOSH_VERSION`
///    environment variable (e.g. a build from a tarball).
/// 3. If neither options work, fall back to the string "unknown".
///
/// This is used to display version numbers at runtime in different
/// josh components.
pub const VERSION: &str = git_version::git_version!(
    args = ["--tags", "--always", "--dirty=-modified"],
    fallback = match option_env!("JOSH_VERSION") {
        Some(v) => v,
        None => "unknown",
    },
);

const FRAGMENT: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b'/')
    .add(b'*')
    .add(b' ')
    .add(b'~')
    .add(b'^')
    .add(b':')
    .add(b'?')
    .add(b'[')
    .add(b']')
    .add(b'{')
    .add(b'}')
    .add(b'@')
    .add(b'\\');

pub fn to_ns(path: &str) -> String {
    percent_encoding::utf8_percent_encode(path.trim_matches('/'), FRAGMENT).to_string()
}

pub fn from_ns(path: &str) -> String {
    percent_encoding::percent_decode_str(path.trim_matches('/'))
        .decode_utf8_lossy()
        .to_string()
}

pub fn to_filtered_ref(upstream_repo: &str, filter_spec: &str) -> String {
    format!(
        "josh/filtered/{}/{}",
        to_ns(upstream_repo),
        to_ns(filter_spec)
    )
}

#[macro_export]
macro_rules! regex_parsed {
    ($name:ident, $re:literal,  [$( $i:ident ),+]) => {

        struct $name {
            $(
                $i: String,
            )+
        }

impl $name {
    fn from_str(path: &str) -> Option<$name> {
        use std::sync::LazyLock;
        static REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new($re)
                .expect("can't compile regex")
        });
        let caps = REGEX.captures(&path)?;
        let as_str = |x: regex::Match| x.as_str().to_owned();

        return Some($name {
            $(
            $i: caps.name(stringify!($i)).map(as_str).unwrap_or("".to_owned()),
            )+
        });
    }
}
    }
}

/// Clear the disposable on-disk cache used by benchmarks and tests.
///
/// Transaction-local memoization expires with its owner. Filter interning and optimizer
/// memoization are structural and remain valid independently of repository data.
/// A configured remote backend can repopulate the sled cache.
pub fn reset_caches() -> anyhow::Result<()> {
    cache::sled_clear()?;
    Ok(())
}

pub fn cached_filter_commit(
    transaction: &cache::Transaction,
    filterobj: filter::Filter,
    oid: gix_hash::ObjectId,
) -> anyhow::Result<Option<gix_hash::ObjectId>> {
    let original_commit = objects::peel_to_commit(transaction.odb(), oid)?;
    if let Some(cached) = transaction
        .memo()
        .references
        .get(&filterobj.id(), &oid)
        .filter(|oid| transaction.odb().contains(*oid))
    {
        return Ok(Some(cached));
    }
    let optimized = filter::opt::optimize(filterobj);
    let Some(cached) = transaction.get_cached(optimized, original_commit)? else {
        return Ok(None);
    };
    transaction
        .memo()
        .references
        .insert(filterobj.id(), oid, cached);
    Ok(Some(cached))
}

#[tracing::instrument(level = tracing::Level::TRACE, skip(transaction))]
pub fn filter_commit(
    transaction: &cache::Transaction,
    filterobj: filter::Filter,
    oid: gix_hash::ObjectId,
) -> anyhow::Result<gix_hash::ObjectId> {
    // A chained filter feeds the previous step's freshly built commit in here, so the peel
    // has to see the transaction's buffered objects.
    let original_commit = objects::peel_to_commit(transaction.odb(), oid)?;

    let filter_commit = if let Some(s) = transaction
        .memo()
        .references
        .get(&filterobj.id(), &oid)
        .filter(|oid| transaction.odb().contains(*oid))
    {
        s
    } else {
        tracing::trace!("apply_to_commit");

        filter::apply_to_commit(filterobj, original_commit, transaction)?
    };

    transaction
        .memo()
        .references
        .insert(filterobj.id(), oid, filter_commit);

    Ok(filter_commit)
}

pub fn filter_refs(
    transaction: &cache::Transaction,
    filterobj: filter::Filter,
    refs: &[(String, gix_hash::ObjectId)],
) -> (
    Vec<(String, gix_hash::ObjectId)>,
    Vec<(String, anyhow::Error)>,
) {
    let s = tracing::Span::current();
    let _e = s.enter();
    let mut updated = vec![];
    let mut errors = vec![];

    tracing::trace!("filter_refs");

    for k in refs {
        let oid = match filter_commit(transaction, filterobj, k.1) {
            Ok(oid) => oid,
            Err(e) => {
                errors.push((k.0.to_string(), e));
                tracing::event!(
                    tracing::Level::WARN,
                    msg = "filter_refs: Can't filter reference",
                    warn = true,
                    from = k.0.as_str(),
                );
                gix_hash::ObjectId::null(gix_hash::Kind::Sha1)
            }
        };
        updated.push((k.0.to_string(), oid));
    }

    (updated, errors)
}

pub fn update_refs(transaction: &cache::Transaction, updated: Vec<(String, gix_hash::ObjectId)>) {
    for (refn, filtered_commit) in updated.into_iter() {
        if filtered_commit.is_null() {
            continue;
        }

        if let Err(e) =
            transaction.update_ref(&refn, cache::Expected::Any, filtered_commit, "update_refs")
        {
            tracing::error!(
                error = %e,
                filtered_commit = %filtered_commit,
                refn = %refn,
                "can't update reference",
            );
        }
    }
}

pub fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut components = path.components().peekable();
    let mut ret = if let Some(c @ std::path::Component::Prefix(..)) = components.peek().cloned() {
        components.next();
        std::path::PathBuf::from(c.as_os_str())
    } else {
        std::path::PathBuf::new()
    };

    for component in components {
        match component {
            std::path::Component::Prefix(..) => unreachable!(),
            std::path::Component::RootDir => {
                ret.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                ret.pop();
            }
            std::path::Component::Normal(c) => {
                ret.push(c);
            }
        }
    }
    ret
}
