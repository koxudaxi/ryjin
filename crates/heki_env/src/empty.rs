//! Contracts that check nothing: no code can break one that guards nothing, judges no code, or
//! forbids nothing, so a run without reports would say nothing about them.

use crate::problem::{Docs, Problem};
use crate::{ConfigError, HekiConfig};

/// What a contract leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lacks {
    /// The list of this key, which names what the contract is about.
    Subject(&'static str),
    /// Every key that forbids something, of an effect boundary.
    Ban,
}

/// A contract that checks nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyContract {
    kind: &'static str,
    /// `None` for a table without `name`.
    name: Option<String>,
    lacks: Lacks,
}

impl std::fmt::Display for EmptyContract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = self.kind;
        let contract = match &self.name {
            Some(name) => format!("{kind} `{name}`"),
            None => format!("a {kind} contract without `name`"),
        };
        match self.lacks {
            Lacks::Subject(key) => write!(f, "`{key}` of {contract} lists nothing")?,
            Lacks::Ban => write!(f, "{contract} forbids nothing")?,
        }
        f.write_str(", so the contract checks nothing")
    }
}

impl EmptyContract {
    /// The error, `problem` holding its first line and place.
    pub(crate) fn explain(&self, problem: Problem) -> Problem {
        let help = match (self.kind, self.lacks) {
            (_, Lacks::Ban) => {
                "say what its scopes must not reach in `forbid`, `forbid-writes`, `forbid-reads`, or `forbid-calls` (`forbid = [\"blocking\"]`), or remove the table"
            }
            ("call-owners", _) => {
                "list the functions it guards (`targets = [\"pkg.models.Order.pay\"]`), or remove the table"
            }
            ("readonly-returns", _) => {
                "list the functions whose results it guards (`producers = [\"pkg.schema.load\"]`), or remove the table"
            }
            ("effect-boundaries", _) => {
                "list the code it is about (`scopes = [\"pkg.domain.*\"]`), or remove the table"
            }
            ("import-boundaries", _) => {
                "list the modules it judges (`importers = [\"pkg.domain.*\"]`), leave the key out to judge every module, or remove the table"
            }
            _ => {
                "list the attributes it guards (`targets = [\"pkg.models.Order.status\"]`), or remove the table"
            }
        };
        problem.help(help).docs(Docs::of_table(self.kind))
    }
}

/// The first contract of `config`, whose defaults and groups are written out, that checks nothing.
pub(crate) fn check(config: &HekiConfig) -> Result<(), ConfigError> {
    fn of<'c, T>(
        kind: &'static str,
        tables: &'c [T],
        lacks: impl Fn(&'c T) -> (&'c str, Option<Lacks>) + 'c,
    ) -> impl Iterator<Item = (&'static str, usize, &'c str, Lacks)> + 'c {
        (tables.iter().enumerate()).filter_map(move |(i, table)| {
            let (name, lacks) = lacks(table);
            Some((kind, i, name, lacks?))
        })
    }
    let targets = |empty: bool| empty.then_some(Lacks::Subject("targets"));
    let mut found = (of("write-owners", &config.write_owners, |r| {
        (&r.name, targets(r.targets.is_empty()))
    }))
    .chain(of("read-owners", &config.read_owners, |r| {
        (&r.name, targets(r.targets.is_empty()))
    }))
    .chain(of("call-owners", &config.call_owners, |r| {
        (&r.name, targets(r.targets.is_empty()))
    }))
    .chain(of("invalidation", &config.invalidation, |r| {
        (&r.name, targets(r.targets.is_empty()))
    }))
    .chain(of("readonly-returns", &config.readonly_returns, |r| {
        let empty = r.producers.is_empty();
        (&r.name, empty.then_some(Lacks::Subject("producers")))
    }))
    .chain(of("effect-boundaries", &config.effect_boundaries, |r| {
        // `allow-writes` or `allow-reads` without its ban has an error that names the missing key.
        let forbids_nothing = r.allow_writes.is_empty()
            && r.allow_reads.is_empty()
            && r.forbid.is_empty()
            && r.forbid_writes.is_empty()
            && r.forbid_reads.is_empty()
            && r.forbid_calls.is_empty();
        let lacks = if r.scopes.is_empty() {
            Some(Lacks::Subject("scopes"))
        } else {
            forbids_nothing.then_some(Lacks::Ban)
        };
        (&r.name, lacks)
    }))
    .chain(of("import-boundaries", &config.import_boundaries, |r| {
        // Without the key the contract judges every module.
        let empty = r.importers.as_ref().is_some_and(Vec::is_empty);
        (&r.name, empty.then_some(Lacks::Subject("importers")))
    }));
    let Some((kind, index, name, lacks)) = found.next() else {
        return Ok(());
    };
    let at = (config.sources.contract(kind, index)).expect("the fold places every contract");
    let named = !config.derived_names.contains(&(kind, index));
    Err(ConfigError::Empty {
        path: at.path.clone(),
        position: Some((at.place.line, at.column)),
        contract: EmptyContract {
            kind,
            name: named.then(|| name.to_owned()),
            lacks,
        },
    })
}
