//! §spec mapa-do-projeto
//!
//! The junction between what a spec decided and what the code implements, both halves of it.
//!
//! The lexical half reads `§` references out of a source file. The joining half — [`join`] —
//! checks them against the approved decisions and says, one decision at a time, how firmly that
//! decision is tied to code.
//!
//! Sound where it matters, visibly approximate where it does not: a bare citation names a section
//! and no document, so every positive join is a guess ([`Anchor::Ambiguous`]), while a section no
//! file names anywhere is sound ([`Anchor::Silent`]). A document is named only where the file said
//! which: a slug after the citation (the override) or a `§spec` header line (the default, see
//! [`declaration`]). [`Citation::named`] is a candidate, never a verdict; refusing to guess at
//! this layer is what keeps [`names_document`]'s rejection worth anything.

use crate::map::intent::Kind;
use crate::map::store::{AnchorRecord, Decision};
use crate::map::{Foreign, Module};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// One `§` reference found in a source file.
///
/// Ordering is lexical rather than numeric, because the derived `Ord` compares `section` as the
/// string it is: `§10` sorts before `§2`, and `6.2` lands between `6.19` and `6.20` with no cue
/// that anything is wrong. It stays lexical for determinism; a caller can re-sort for display.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Citation {
    /// The section label, normalized: `7`, `6.4`, `5.3a`. Never the `§`, and never the
    /// punctuation that happened to follow it.
    pub section: String,
    /// The word that followed it, or — when nothing did — the document its file declared.
    ///
    /// A **candidate** for a document slug and not a document — see the module doc. The join
    /// checks it against the project's real spec slugs and drops it when it is not one; that
    /// holds for a value inherited from a [`declaration`] too. A caller cannot tell the two
    /// origins apart, and does not need to.
    pub named: Option<String>,
}

/// Every `§` reference in a source file, deduplicated and ordered.
///
/// **Deliberately not a parser**, the same way [`crate::map::rust_imports`] is not: a
/// `§` inside a string literal, a comment, or a doc-comment example counts. The error that
/// produces is one extra row in a file already naming that section.
///
/// Dedup is by the whole citation, so `§7` and `§7 some-slug` in one file yield two rows that the
/// join resolves separately. A file's [`declaration`] is the default and a citation's own tail is
/// the override, applied here in one `or_else`. A tail that cannot name any document (fewer than
/// two hyphen-separated segments, see [`could_name_a_document`]) is prose and the declaration
/// stands; a hyphenated misspelling still overrides and lands ambiguous.
pub fn citations(source: &str) -> BTreeSet<Citation> {
    // Read once, before the scan, and not per citation: the answer is a property of the file.
    let declared = declared_document(source);

    let mut found = BTreeSet::new();
    for (index, _) in source.match_indices('§') {
        let rest = &source[index + '§'.len_utf8()..];
        // `§§7` needs no special case: the first sign is followed by a sign, reads no number,
        // and is skipped, while the second reads `7`. One citation, without a rule for it.
        let Some((section, taken)) = leading_number(rest) else {
            continue;
        };
        found.insert(Citation {
            section,
            named: candidate(&rest[taken..])
                .filter(|tail| could_name_a_document(tail))
                .or_else(|| declared.clone()),
        });
    }
    found
}

/// The document a file declares, or `None` when it declares none.
///
/// **One answer to *which document is this file's*, and both callers borrow it.** [`citations`]
/// and [`crate::map::Module::spec`] share it, so they cannot disagree about a file with two headers.
pub fn declared_document(source: &str) -> Option<String> {
    match declaration(source) {
        Declaration::Absent => None,
        Declaration::Named(slug) => Some(slug),
        // First occurrence wins — see [`Declaration::Repeated`] for why the rule is positional.
        Declaration::Repeated(slugs) => slugs.into_iter().next(),
    }
}

/// The marker a file writes to say which document its bare `§` numbers belong to.
///
/// It cannot collide with a citation, because [`citations`] matches `§` followed by a digit and
/// `s` is not one. It is a substring, so it works inside any comment syntax without a per-language
/// parser. The slug is read by [`candidate`], the same function and shape rule as a slug written
/// after a section number, so the marker is inert unless something slug-shaped follows one space.
const DECLARATION: &str = "§spec";

/// What a file said about which document its bare `§` numbers belong to.
///
/// **Three states and not an `Option<String>`**, because *said nothing* and *said it twice* are
/// different facts and the second is a defect. Collapsing them would hand every caller a slug
/// with no way to know the file contradicted itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declaration {
    /// No `§spec` line, or none with a slug after it. The file's citations stay bare.
    Absent,
    /// One declaration. The file's bare citations name this document.
    Named(String),
    /// More than one, in the order the file wrote them. **The first wins**, and the rest are
    /// carried rather than dropped. The resolution is positional (a header sits at the top, and
    /// refusing both would make the convention unusable for files whose fixtures name several
    /// documents). The variant surfaces the defect in the type, not on the map, because files that
    /// document this convention trip it legitimately.
    Repeated(Vec<String>),
}

/// The document a file declared for its bare `§` numbers, and whether it declared more than once.
///
/// A `§spec` inside a string literal is still read, as a `§7` inside one still counts:
/// [`citations`] is deliberately not a parser and neither is this. The cost is one extra
/// candidate on citations that were already bare, in a file already talking about the convention.
pub fn declaration(source: &str) -> Declaration {
    let mut found: Vec<String> = Vec::new();
    for (index, _) in source.match_indices(DECLARATION) {
        // `candidate` wants the one space and the slug shape, so `§specular …` reads as prose and
        // `§spec` alone declares nothing.
        if let Some(slug) = candidate(&source[index + DECLARATION.len()..]) {
            found.push(slug);
        }
    }
    match found.len() {
        0 => Declaration::Absent,
        1 => Declaration::Named(found.swap_remove(0)),
        _ => Declaration::Repeated(found),
    }
}

/// The section number a piece of text begins with, and how many bytes it took.
///
/// Digits, then any number of `.digits` groups, then a single lowercase letter — one that a
/// digit precedes and no second letter follows, so `§4.a` is not `4.a` and `§7ab` is not `7a`.
/// A `.` continues the number only when a digit follows it, so `§4.` and `§5.2).` end cleanly.
///
/// `pub` for [`crate::map::anchor::marks`], which needs WHERE a file wrote each citation; a looser
/// search for the literal `§6.4` would also find `§6.44`.
pub fn leading_number(text: &str) -> Option<(String, usize)> {
    let mut number = String::new();
    let mut end = 0;
    let mut after_digit = false;

    for (at, character) in text.char_indices() {
        if character.is_ascii_digit() {
            number.push(character);
            end = at + 1;
            after_digit = true;
            continue;
        }
        if character == '.'
            && after_digit
            && text[at + 1..].starts_with(|next: char| next.is_ascii_digit())
        {
            number.push(character);
            end = at + 1;
            after_digit = false;
            continue;
        }
        // `§5.3a`, `§6c` — the letter is taken only when it is the LAST one: `§7ab` is section
        // `7` with `ab` as prose, not section `7a` with the `b` quietly dropped. Everywhere else
        // an unexpected shape ends the number and the tail becomes prose; truncating would be the
        // one place this module answers wrongly instead of answering less.
        if character.is_ascii_lowercase()
            && after_digit
            && !text[at + 1..]
                .chars()
                .next()
                .is_some_and(|following| following.is_ascii_lowercase())
        {
            number.push(character);
            end = at + 1;
        }
        break;
    }

    if number.is_empty() {
        None
    } else {
        Some((number, end))
    }
}

/// The document slug a citation might be carrying, from whatever followed its number.
///
/// One space, then a run of `[a-z0-9-]`. A second space, an uppercase letter, or an apostrophe
/// all leave the run empty, and an empty run is not a candidate.
///
/// A hyphen at either end and an all-digit run are refused by shape, since no slug has them. A
/// word like `rule` still comes back a candidate: only the join knows whether it is a document.
fn candidate(rest: &str) -> Option<String> {
    let after = rest.strip_prefix(' ')?;
    let word: String = after
        .chars()
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    if word.is_empty()
        || word.starts_with('-')
        || word.ends_with('-')
        || word.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(word)
}

/// Whether a candidate could name any document at all, which is a question about its shape and
/// not about its meaning. One segment never names a document, so the guard lives here for every
/// caller.
fn could_name_a_document(candidate: &str) -> bool {
    candidate.split('-').count() >= 2
}

/// The section number a spec heading carries, or `None` when it carries none.
///
/// The input is a heading copied verbatim by a model, so it may wear its `#` markers and a `§`.
/// What follows the number must be whitespace, `.`, `)`, `:` or the end, so `## 2026-08-24 algo`
/// is not section 2026.
pub fn section_number(heading: &str) -> Option<String> {
    // The marker run is taken once: stripping `#` and whitespace together would eat the `#` of an
    // item label, and `### #1 — …` would come back as section 1, colliding with `## 1. …`.
    let text = heading.trim_start().trim_start_matches('#').trim_start();
    let text = text.strip_prefix('§').unwrap_or(text);
    let (number, taken) = leading_number(text)?;
    match text[taken..].chars().next() {
        None => Some(number),
        Some(c) if c.is_whitespace() || c == '.' || c == ')' || c == ':' => Some(number),
        Some(_) => None,
    }
}

/// How firmly one approved decision is tied to code.
///
/// **Four states, because collapsing any two would make the map claim something nobody
/// measured.** *Nothing names this*, *something names it and cannot say which document it meant*,
/// and *there was no number to look for* are different facts; only a citation that names its
/// document earns the word confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    /// A **readable module** names this section and names a document this project has, as in
    /// `§6.4 workspace-de-projeto`. The only state presented as confirmed.
    ///
    /// Readable is part of the definition: a stamp watches the anchor code, and a file this map
    /// cannot read has nothing to watch, so a Go file lands in [`Anchor::Ambiguous`] instead.
    Declared,
    /// Something names this section, and this map cannot confirm it means this decision. **Shown,
    /// never counted as confirmed.**
    ///
    /// Covers two uncertainties the anchor does not tell apart (which document?, and unreadable
    /// code); [`Anchored::modules`] and [`Anchored::foreign`] do.
    Ambiguous,
    /// **Nothing anywhere** names this section — no module, no Go file, no migration, nothing in
    /// any language scanned. The only state unaffected by which document a bare `§` meant.
    ///
    /// It is sound about the comments, not the code: a deleted comment makes it true of the file
    /// and false of the product. [`crate::map::orphan`] asks git which commit dropped the citation.
    Silent,
    /// The heading the decision was copied from carries no number, so nothing could be looked
    /// for. **Not a claim about the code.**
    ///
    /// Kept apart from [`Anchor::Silent`], which reports a search that ran; here none did.
    Unnumbered,
}

/// One approved decision, with everything the structure layer can say about it and nothing more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Anchored {
    pub decision_id: i64,
    /// The line's number within its spec's extraction, carried through untouched so a client can
    /// show the number the owner reads and re-sort.
    pub ordinal: i64,
    pub spec_slug: String,
    /// The heading as the model copied it — `## 4.1 Três tipos de decisão` — and not the number
    /// [`section_number`] read off it. The owner approved this string, so this is the string that
    /// goes back to them; the number is an internal step and shows up only as [`Anchored::anchor`].
    pub section: String,
    pub text: String,
    pub kind: Kind,
    pub anchor: Anchor,
    /// Readable modules naming this section, sorted by path. Empty for [`Anchor::Silent`] and
    /// [`Anchor::Unnumbered`] — in the first case because nothing was found, in the second because
    /// nothing was sought.
    pub modules: Vec<String>,
    /// What somebody wrote down as this decision's files, whatever the comments say today.
    ///
    /// **The only anchor with a memory**: modules and foreign are recomputed from the working tree
    /// on every read, a record survives a deleted comment.
    ///
    /// `None` (nobody wrote anything down) differs from an empty [`AnchorRecord::paths`] (somebody
    /// recorded that none remain). Carried whole because [`crate::map::store::AnchorSource`]
    /// separates a stamp's snapshot from a set the owner chose.
    pub record: Option<AnchorRecord>,
    /// Files naming it in a language this map cannot read — the Go sidecars, mostly.
    ///
    /// **Separate from [`Anchored::modules`] and never merged into it.** *We know something is
    /// there* and *we can see what it is* are different facts, and one list would let the second
    /// borrow the first's confidence.
    pub foreign: Vec<String>,
}

impl Anchored {
    /// The files this decision's code IS, for everything that watches code move.
    ///
    /// **The union of what a record says and what the comments say, and neither alone.**
    ///
    /// Not the record alone, or a module that began claiming the decision after a stamp would go
    /// unnoticed; not the comments alone, or a deleted comment would shrink the watched set. It
    /// excludes [`Anchored::foreign`] (unreadable, so unwatchable) and is sorted and deduplicated
    /// so two readings of an unchanged project agree.
    pub fn watched(&self) -> Vec<String> {
        let mut all: BTreeSet<&str> = self.modules.iter().map(String::as_str).collect();
        if let Some(record) = self.record.as_ref() {
            all.extend(record.paths.iter().map(String::as_str));
        }
        all.into_iter().map(str::to_owned).collect()
    }
}

/// The junction: the intention layer read against the structure layer.
///
/// `decisions` holds *declared, with no code* under [`Anchor::Silent`]; `unclaimed` is *code
/// nobody asked for*; `unmatched` is neither, and on day one is nearly every module. Folding it
/// into `unclaimed` would inflate the number that matters.
///
/// Only modules are placed in a pile: a foreign file has not been read, so no claim is made of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Junction {
    /// Ordered by `spec_slug`, then `ordinal`, then id — see [`join`] for why that is the order a
    /// pure function can give; both readers of the map re-order it by recency before use.
    pub decisions: Vec<Anchored>,
    /// Modules naming no section at all: *code nobody asked for*.
    pub unclaimed: Vec<String>,
    /// Modules naming a section no approved decision names. Neither orphan nor matched.
    pub unmatched: Vec<String>,
    pub counts: Counts,
}

/// The numbers behind the junction's header.
///
/// **They must add up, and a test asserts it:** `declared + ambiguous + silent + unnumbered ==
/// decisions`, and every module is in exactly one of `unclaimed`, `unmatched` or some
/// [`Anchored::modules`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub decisions: usize,
    pub declared: usize,
    pub ambiguous: usize,
    pub silent: usize,
    pub unnumbered: usize,
    pub unclaimed: usize,
    pub unmatched: usize,
}

/// Whether a citation's candidate names this document.
///
/// **The one piece of judgement in this module, and it is deliberately not a vocabulary guess.**
/// Two conditions, both required: the candidate has at least two hyphen-joined segments (a single
/// word like `design` or `de` matches too many slugs), and its segments are a contiguous run of
/// the slug's segments (`workspace-projeto` skips one, so it fails).
///
/// A candidate from a file's [`declaration`] is judged by the same rule: a typo in a header is
/// the case worth failing, and a weaker second rule would govern the confirmed state.
pub fn names_document(candidate: &str, spec_slug: &str) -> bool {
    if !could_name_a_document(candidate) {
        return false;
    }
    let wanted: Vec<&str> = candidate.split('-').collect();
    let slug: Vec<&str> = spec_slug.split('-').collect();
    slug.windows(wanted.len())
        .any(|run| run == wanted.as_slice())
}

/// What one file's citations say about one decision.
///
/// Ordered so that the strongest wins when a file says several things at once, which is common.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Evidence {
    /// This file says nothing about that section. Not the same as saying nothing at all.
    Nothing,
    /// It names the section without saying which document, or names it after a word that is no
    /// document of this project.
    Ambiguous,
    /// It names the section and names this decision's document.
    Declared,
}

/// What one file's citations say about one section of one document.
///
/// **Grouped by section, never counted by row.** [`citations`] deduplicates by the whole citation
/// and not by section, because collapsing by section would mean choosing which citation to keep.
/// A citation naming another document of this project is skipped, not counted as ambiguous.
pub fn evidence(
    cites: &[Citation],
    section: &str,
    spec_slug: &str,
    spec_slugs: &[String],
) -> Evidence {
    let mut found = Evidence::Nothing;
    for cite in cites.iter().filter(|cite| cite.section == section) {
        let says = match &cite.named {
            Some(candidate) if names_document(candidate, spec_slug) => Evidence::Declared,
            Some(candidate)
                if spec_slugs
                    .iter()
                    .any(|slug| names_document(candidate, slug)) =>
            {
                continue;
            }
            _ => Evidence::Ambiguous,
        };
        found = found.max(says);
    }
    found
}

/// Read the approved decisions against the structure layer, and say what does not match.
///
/// **Sound where it matters, visibly approximate where it does not**, and the payload says which
/// is which. Decisions are ordered by spec slug, ordinal, then id: the order a pure function can
/// give, which readers re-sort by recency.
pub fn join(
    decisions: &[Decision],
    modules: &[Module],
    foreign: &[Foreign],
    spec_slugs: &[String],
    records: &BTreeMap<i64, AnchorRecord>,
) -> Junction {
    let mut order: Vec<&Decision> = decisions.iter().collect();
    order.sort_by(|left, right| {
        left.spec_slug
            .cmp(&right.spec_slug)
            .then_with(|| left.ordinal.cmp(&right.ordinal))
            .then_with(|| left.id.cmp(&right.id))
    });

    let mut anchored: Vec<Anchored> = Vec::with_capacity(order.len());
    let mut matched: BTreeSet<&str> = BTreeSet::new();

    for decision in order {
        let (anchor, named_by, abroad) = match section_number(&decision.section) {
            None => (Anchor::Unnumbered, Vec::new(), Vec::new()),
            Some(section) => {
                let mut named_by: Vec<String> = Vec::new();
                let mut declared = false;
                for module in modules {
                    let says = evidence(&module.cites, &section, &decision.spec_slug, spec_slugs);
                    if says == Evidence::Nothing {
                        continue;
                    }
                    declared |= says == Evidence::Declared;
                    named_by.push(module.path.clone());
                    matched.insert(module.path.as_str());
                }
                // A foreign file's verdict is read for presence only, and `Evidence::Declared`
                // from one is deliberately not promoted — see [`Anchor::Ambiguous`]. The call is
                // still the same one, so a slug in a Go file is skipped or kept by exactly the
                // rule that governs a module, and the two cannot drift apart.
                let mut abroad: Vec<String> = foreign
                    .iter()
                    .filter(|file| {
                        evidence(&file.cites, &section, &decision.spec_slug, spec_slugs)
                            != Evidence::Nothing
                    })
                    .map(|file| file.path.clone())
                    .collect();
                named_by.sort();
                abroad.sort();

                let anchor = if declared {
                    Anchor::Declared
                } else if named_by.is_empty() && abroad.is_empty() {
                    Anchor::Silent
                } else {
                    Anchor::Ambiguous
                };
                (anchor, named_by, abroad)
            }
        };

        // A file somebody wrote down as this decision's is claimed, whether or not it says so.
        // Leaving it in `unclaimed` would list it as *code nobody asked for* while a table row
        // claims it.
        let record = records.get(&decision.id).cloned();
        if let Some(record) = record.as_ref() {
            for path in &record.paths {
                if let Some(module) = modules.iter().find(|module| &module.path == path) {
                    matched.insert(module.path.as_str());
                }
            }
        }

        anchored.push(Anchored {
            decision_id: decision.id,
            ordinal: decision.ordinal,
            spec_slug: decision.spec_slug.clone(),
            section: decision.section.clone(),
            text: decision.text.clone(),
            kind: decision.kind,
            anchor,
            modules: named_by,
            record,
            foreign: abroad,
        });
    }

    let mut unclaimed: Vec<String> = Vec::new();
    let mut unmatched: Vec<String> = Vec::new();
    for module in modules {
        // `matched` also holds every file a record names, which keeps a recorded file out of BOTH
        // piles: a file with no `§` that somebody wrote down as a decision's code is claimed, and
        // reporting it as *code nobody asked for* would be wrong.
        if matched.contains(module.path.as_str()) {
            continue;
        }
        if module.cites.is_empty() {
            unclaimed.push(module.path.clone());
        } else {
            unmatched.push(module.path.clone());
        }
    }
    unclaimed.sort();
    unmatched.sort();

    let counts = Counts {
        decisions: anchored.len(),
        declared: tally(&anchored, &Anchor::Declared),
        ambiguous: tally(&anchored, &Anchor::Ambiguous),
        silent: tally(&anchored, &Anchor::Silent),
        unnumbered: tally(&anchored, &Anchor::Unnumbered),
        unclaimed: unclaimed.len(),
        unmatched: unmatched.len(),
    };

    Junction {
        decisions: anchored,
        unclaimed,
        unmatched,
        counts,
    }
}

/// How many of these landed in one state.
///
/// Counted off the built list rather than incremented while building it. An accumulator would be a
/// second place the four states are enumerated, and the two could drift apart.
fn tally(anchored: &[Anchored], anchor: &Anchor) -> usize {
    anchored.iter().filter(|one| &one.anchor == anchor).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::Reader;
    use crate::map::store::AnchorSource;

    /// Dogfood: the whole junction, against a real database and a real repository.
    ///
    /// `#[ignore]` for the reason `map_anchor`'s repository scan is ignored: it reads one
    /// particular checkout and one particular database, and an ordinary `cargo test` has neither.
    #[tokio::test]
    #[ignore]
    async fn the_junction_answers_about_a_real_repository() {
        let (Ok(db), Ok(root), Ok(project)) = (
            std::env::var("NUCLEOS_MAP_DOGFOOD_DB"),
            std::env::var("NUCLEOS_MAP_DOGFOOD_ROOT"),
            std::env::var("NUCLEOS_MAP_DOGFOOD_PROJECT"),
        ) else {
            panic!("set NUCLEOS_MAP_DOGFOOD_DB, _ROOT and _PROJECT");
        };

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db)
                    .create_if_missing(false)
                    .read_only(true),
            )
            .await
            .expect("the dogfood database opens");

        let tree = std::path::PathBuf::from(&root);
        let structure = crate::map::structure(&tree).expect("the tree walks");
        let on_disk: Vec<String> = crate::map::intent::specs_in(&tree)
            .iter()
            .map(|path| crate::map::intent::spec_slug(path))
            .collect();

        let decisions = crate::map::store::approved(&pool, &project).await.unwrap();
        let mut slugs = crate::map::store::slugs(&pool, &project).await.unwrap();
        slugs.extend(on_disk);
        slugs.sort();
        slugs.dedup();
        let records = crate::map::store::anchors(&pool, &project).await.unwrap();

        let junction = join(
            &decisions,
            &structure.modules,
            &structure.foreign,
            &slugs,
            &records,
        );

        println!("--- {} ---", project);
        println!(
            "modules {}, foreign {}, documents {}, approved decisions {}",
            structure.modules.len(),
            structure.foreign.len(),
            slugs.len(),
            junction.counts.decisions
        );
        println!("{:?}", junction.counts);
        for row in &junction.decisions {
            println!(
                "  [{:?}] {} | {} | files: {}",
                row.anchor,
                row.ordinal,
                row.section,
                if row.modules.is_empty() {
                    "-".to_owned()
                } else {
                    row.modules.join(", ")
                }
            );
            if let Some(record) = row.record.as_ref() {
                println!(
                    "        recorded ({:?}): {}",
                    record.source,
                    record.paths.join(", ")
                );
            }
        }
        println!(
            "unclaimed {} (code nobody asked for)",
            junction.unclaimed.len()
        );
        for path in junction.unclaimed.iter().take(10) {
            println!("  {}", path);
        }
        println!(
            "unmatched {} (cites a section no approved decision names)",
            junction.unmatched.len()
        );
        for path in junction.unmatched.iter().take(10) {
            println!("  {}", path);
        }

        let counts = &junction.counts;
        assert_eq!(
            counts.declared + counts.ambiguous + counts.silent + counts.unnumbered,
            counts.decisions,
            "the header has to reconcile on real data too"
        );
    }

    /// The single citation in `source`, or a failure naming what was found instead.
    fn only(source: &str) -> Citation {
        let found = citations(source);
        assert_eq!(
            found.len(),
            1,
            "expected one citation in {source:?}: {found:?}"
        );
        found.into_iter().next().expect("one citation")
    }

    /// Real slugs, so a candidate is checked against documents that actually exist.
    const SLUGS: [&str; 2] = [
        "2026-08-22-workspace-de-projeto-design",
        "2026-08-24-mapa-do-projeto-design",
    ];

    fn slugs() -> Vec<String> {
        SLUGS.iter().map(|slug| (*slug).to_owned()).collect()
    }

    /// A document name that no real repository has, so a fixture passes only by the rule and not
    /// by accident of a real slug.
    const FIXTURE: &str = "documento-de-fixture";
    /// The full slug [`FIXTURE`] names, for the fixtures that need the join to accept it.
    const FIXTURE_SPEC: &str = "2026-01-01-documento-de-fixture-design";
    /// A slug no slug list in this file ever contains — the typo case.
    const NO_SUCH_DOCUMENT: &str = "documento-que-nao-existe";

    /// An approved decision. `section` arrives exactly as a model copied it out of the document.
    fn decided(id: i64, spec_slug: &str, section: &str, ordinal: i64) -> Decision {
        Decision {
            id,
            spec_slug: spec_slug.to_owned(),
            section: section.to_owned(),
            ordinal,
            text: format!("decision {id}"),
            kind: Kind::Character,
            brain: "local".to_owned(),
            extracted_at: "2026-08-24T00:00:00Z".to_owned(),
            approved_at: Some("2026-08-24T01:00:00Z".to_owned()),
        }
    }

    fn cited(cites: &[(&str, Option<&str>)]) -> Vec<Citation> {
        cites
            .iter()
            .map(|(section, named)| Citation {
                section: (*section).to_owned(),
                named: named.map(str::to_owned),
            })
            .collect()
    }

    fn module_at(path: &str, cites: &[(&str, Option<&str>)]) -> Module {
        Module {
            path: path.to_owned(),
            reader: Reader::Rust,
            declares: !cites.is_empty(),
            cites: cited(cites),
            // Built from a list of citations and not from a source, so there is no header to read.
            spec: None,
            tested: false,
        }
    }

    /// A module whose citations are read out of real source text rather than handed over as
    /// tuples.
    fn module_reading(path: &str, source: &str) -> Module {
        Module {
            path: path.to_owned(),
            reader: Reader::Rust,
            declares: crate::map::cites_section(source),
            cites: citations(source).into_iter().collect(),
            spec: declared_document(source),
            tested: false,
        }
    }

    fn foreign_at(path: &str, cites: &[(&str, Option<&str>)]) -> Foreign {
        Foreign {
            path: path.to_owned(),
            cites: cited(cites),
            spec: None,
        }
    }

    /// One decision's files, written down.
    fn recorded(id: i64, paths: &[&str], source: AnchorSource) -> BTreeMap<i64, AnchorRecord> {
        BTreeMap::from([(
            id,
            AnchorRecord {
                paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                source,
                recorded_at: "2026-08-27T10:00:00+00:00".to_owned(),
            },
        )])
    }

    /// A project where nobody has written down which files any decision's code is.
    ///
    /// For tests about what the COMMENTS say, the half of the junction with no memory.
    fn unrecorded() -> BTreeMap<i64, AnchorRecord> {
        BTreeMap::new()
    }

    /// The one decision of a junction built from one decision.
    fn single(junction: &Junction) -> &Anchored {
        assert_eq!(junction.decisions.len(), 1, "{:?}", junction.decisions);
        &junction.decisions[0]
    }

    /// A decision whose comment is deleted keeps the files that were written down for it.
    #[test]
    fn a_deleted_comment_does_not_erase_a_record() {
        let decisions = vec![decided(1, SLUGS[1], "## 7.1 Uma decisão", 1)];
        // Not one module names §7.1 any more.
        let modules = vec![module_at("core/src/a.rs", &[("9", None)])];

        let junction = join(
            &decisions,
            &modules,
            &[],
            &slugs(),
            &recorded(1, &["core/src/a.rs"], AnchorSource::Owner),
        );

        let row = single(&junction);
        assert_eq!(
            row.anchor,
            Anchor::Silent,
            "no comment names it, and that is true"
        );
        assert!(row.modules.is_empty());
        let record = row
            .record
            .as_ref()
            .expect("the record survives the comment");
        assert_eq!(record.paths, ["core/src/a.rs"]);
        assert_eq!(record.source, AnchorSource::Owner);
    }

    /// A recorded file leaves `unclaimed`, the pile that means *nothing claims this module*, and
    /// does not move to `unmatched` either.
    #[test]
    fn a_recorded_file_is_not_code_nobody_asked_for() {
        let decisions = vec![decided(1, SLUGS[1], "## 7.1 Uma decisão", 1)];
        // A module that cites nothing at all — the plainest member of `unclaimed`.
        let modules = vec![module_at("core/src/silent.rs", &[])];

        let before = join(&decisions, &modules, &[], &slugs(), &unrecorded());
        assert_eq!(before.unclaimed, ["core/src/silent.rs"]);
        assert_eq!(before.counts.unclaimed, 1);

        let after = join(
            &decisions,
            &modules,
            &[],
            &slugs(),
            &recorded(1, &["core/src/silent.rs"], AnchorSource::Owner),
        );
        assert!(after.unclaimed.is_empty(), "{:?}", after.unclaimed);
        assert_eq!(after.counts.unclaimed, 0);
        assert!(
            after.unmatched.is_empty(),
            "and it is not moved to the other pile either"
        );
    }

    /// [`Anchored::watched`] is the union, and neither half alone.
    ///
    /// The record alone would drop `Lapse::Moved`'s `added` question, and the comments alone would
    /// lose a deleted citation.
    #[test]
    fn what_is_watched_is_the_record_and_the_comments_together() {
        let decisions = vec![decided(1, SLUGS[1], "## 7.1 Uma decisão", 1)];
        let modules = vec![module_at("core/src/newcomer.rs", &[("7.1", None)])];

        let junction = join(
            &decisions,
            &modules,
            &[foreign_at("sidecars/echo/main.go", &[("7.1", None)])],
            &slugs(),
            &recorded(1, &["core/src/written-down.rs"], AnchorSource::Stamp),
        );

        let row = single(&junction);
        assert_eq!(
            row.watched(),
            ["core/src/newcomer.rs", "core/src/written-down.rs"]
        );
        assert_eq!(
            row.foreign,
            ["sidecars/echo/main.go"],
            "read, and not watched"
        );
    }

    /// An empty record is an assertion and leaves nothing watched.
    ///
    /// *These files were this decision's and now none are* differs from never having written
    /// anything down, and that has to survive all the way to [`Anchored::watched`].
    #[test]
    fn an_empty_record_leaves_nothing_watched_and_is_still_a_record() {
        let decisions = vec![decided(1, SLUGS[1], "## 7.1 Uma decisão", 1)];

        let junction = join(
            &decisions,
            &[],
            &[],
            &slugs(),
            &recorded(1, &[], AnchorSource::Owner),
        );

        let row = single(&junction);
        assert!(row.watched().is_empty());
        assert!(
            row.record
                .as_ref()
                .is_some_and(|record| record.paths.is_empty()),
            "an empty record is present, not absent"
        );
    }

    #[test]
    fn a_bare_section_number_is_the_whole_citation() {
        let citation = only("//! §7 — and nothing else is claimed");
        assert_eq!(citation.section, "7");
    }

    #[test]
    fn a_subsection_keeps_the_dot_that_joins_its_digits() {
        assert_eq!(only("/// drawn by §6.4").section, "6.4");
    }

    #[test]
    fn a_closing_bracket_ends_the_number_and_is_not_part_of_it() {
        // The `)` closes the bracket the sentence opened; the `)` and the `.` belong to the prose.
        let citation = only("// (the rule lives in §5.2).");
        assert_eq!(citation.section, "5.2");
        assert_eq!(citation.named, None);
    }

    #[test]
    fn a_dot_with_no_digit_after_it_is_the_sentence_and_not_the_number() {
        let citation = only("// this is what is asked by §4.");
        assert_eq!(citation.section, "4");
        assert_eq!(citation.named, None);
    }

    #[test]
    fn an_apostrophe_ends_the_number_and_names_nothing() {
        let citation = only("// §9's second paragraph");
        assert_eq!(citation.section, "9");
        assert_eq!(citation.named, None);
    }

    #[test]
    fn a_lowercase_letter_after_a_digit_belongs_to_the_section() {
        assert_eq!(only("// guarded by §5.3a").section, "5.3a");
    }

    #[test]
    fn a_letter_suffix_is_read_at_every_depth_of_the_number() {
        // `§6.0b`, `§4.4a` and `§6c` are all real shapes here. Dropping the letter would merge
        // `§6.0b` into `§6.0`, which is a different decision.
        assert_eq!(only("// §6.0b").section, "6.0b");
        assert_eq!(only("// §6c").section, "6c");
        assert_eq!(only("// §4.4a").section, "4.4a");
    }

    #[test]
    fn a_section_sign_with_no_digit_after_it_is_not_a_citation() {
        // A `§` is not a citation by itself, and a number is not one either when a space or a
        // letter stands between them. Reporting one anyway would put a row on the map that
        // points at nothing, which is exactly the silent wrongness this module refuses.
        assert!(citations("// the § symbol").is_empty());
        assert!(citations("// §x").is_empty());
        assert!(citations("// § 7").is_empty());
    }

    #[test]
    fn a_doubled_section_sign_still_yields_one_citation() {
        let citation = only("// see §§7 for both");
        assert_eq!(citation.section, "7");
    }

    #[test]
    fn two_mentions_of_the_same_section_in_one_file_are_one_citation() {
        let source = "//! §6.4 workspace-de-projeto — four kinds\n\
                      /// and §6.4 workspace-de-projeto is why this enum has four variants\n";
        let found = citations(source);
        assert_eq!(found.len(), 1);
        // Asserted, not merely counted: a length of 1 would survive a truncated candidate.
        let citation = found.iter().next().expect("one citation");
        assert_eq!(citation.section, "6.4");
        assert_eq!(citation.named, Some("workspace-de-projeto".to_string()));

        // A bare mention and a slugged one are two citations: collapsing them would keep one and
        // discard the one that might have been the slug. Keeping both costs a row and loses nothing.
        let mixed = "// §7, and later §7 outro-documento";
        assert_eq!(citations(mixed).len(), 2);

        // A one-word tail is prose, never a claim about a document, so these two mentions
        // collapse into one citation.
        assert_eq!(citations("// §7, and later §7 rule").len(), 1);
    }

    #[test]
    fn a_citation_inside_a_string_literal_counts() {
        // **Deliberately not a parser.** A `§` inside a string literal is indistinguishable
        // from one in a doc-comment without reading Rust, and this module does not read Rust.
        let source = r#"let message = "the approval pause is §8.4";"#;
        assert_eq!(only(source).section, "8.4");
    }

    #[test]
    fn the_candidate_is_only_taken_when_it_is_a_single_lowercase_word() {
        // One space, then a run of `[a-z0-9-]`, and nothing else. A slug is written that way
        // and prose is not, so everything else is left as `None` rather than guessed at.
        assert_eq!(only("// §7 The rule").named, None);
        assert_eq!(only("// §7  two spaces").named, None);
        assert_eq!(only("// §7's tail").named, None);
        // The tail is hyphenated so that this test stays about where the run STOPS. A
        // one-segment tail is prose and never reaches the citation — that is the test below.
        assert_eq!(
            only("// §7 uma-regra.").named,
            Some("uma-regra".to_string())
        );
    }

    #[test]
    fn a_one_word_tail_is_prose_and_never_becomes_the_citation_s_document() {
        // A one-segment tail is refused by `names_document` before any slug is consulted, so it
        // is dropped here already.
        assert_eq!(only("/// §4.4 rule").named, None);
        // `candidate` judges no vocabulary: a two-segment tail that names no document is carried
        // through, so the join reports a misspelled override rather than curing it.
        assert_eq!(
            only(&format!("/// §4.4 {NO_SUCH_DOCUMENT}")).named,
            Some(NO_SUCH_DOCUMENT.to_string())
        );
    }

    #[test]
    fn a_prose_tail_does_not_defeat_the_file_s_declaration() {
        // A prose tail such as `of` must not replace the declared document: it matches nothing,
        // and discarding the header would leave the decision ambiguous over an English preposition.
        let source = format!("// §spec {FIXTURE}\n// the two kinds §2.2 of the design\n");
        assert_eq!(only(&source).named, Some(FIXTURE.to_string()));

        // And the half that must NOT change: a tail shaped like a slug still overrides the
        // declaration, so a deliberate exception on one line keeps working.
        let overridden = format!("// §spec {FIXTURE}\n// §2.2 {NO_SUCH_DOCUMENT}\n");
        assert_eq!(only(&overridden).named, Some(NO_SUCH_DOCUMENT.to_string()));
    }

    #[test]
    fn a_slug_survives_whole_with_its_hyphens_and_its_digits() {
        // Hyphens and digits are part of the slug. Truncating at the hyphen would hand the join a
        // *wrong* candidate rather than a missing one, and it could not tell it was cut.
        assert_eq!(
            only("//! §8.4 approval-pause").named,
            Some("approval-pause".to_string())
        );
        assert_eq!(
            only("//! §7 v2-do-plano").named,
            Some("v2-do-plano".to_string())
        );
    }

    #[test]
    fn a_file_that_declares_its_spec_gives_every_bare_citation_that_document() {
        // The document is named once at the top of the file instead of on every citation. Both
        // sections below are bare, and both come back naming the document the file named.
        let source = format!("//! §spec {FIXTURE}\n/// what §6.4, together with §7, is for\n");

        let found: Vec<(String, Option<String>)> = citations(&source)
            .into_iter()
            .map(|cite| (cite.section, cite.named))
            .collect();

        assert_eq!(
            found,
            [
                ("6.4".to_string(), Some(FIXTURE.to_string())),
                ("7".to_string(), Some(FIXTURE.to_string())),
            ]
        );
    }

    #[test]
    fn a_citation_naming_its_own_document_overrides_the_file_s_declaration() {
        // A line that belongs to another document says so next to the citation, not by deleting
        // the header that is right about every other line.
        let source = format!(
            "//! §spec {FIXTURE}\n\
             /// §6.4 workspace-de-projeto — the one line that means somewhere else\n\
             /// and §7, which does not\n"
        );

        let found: Vec<(String, Option<String>)> = citations(&source)
            .into_iter()
            .map(|cite| (cite.section, cite.named))
            .collect();

        assert_eq!(
            found,
            [
                ("6.4".to_string(), Some("workspace-de-projeto".to_string())),
                ("7".to_string(), Some(FIXTURE.to_string())),
            ]
        );
    }

    #[test]
    fn a_second_declaration_in_one_file_is_reported_rather_than_silently_ignored() {
        // First occurrence wins, and the second is handed back rather than dropped. Refusing both
        // would stop the modules that implement this convention from using it, since their
        // fixtures name several documents.
        let source = format!(
            "//! §spec {FIXTURE}\n/// §7, bare\n// and later, wrongly: §spec {NO_SUCH_DOCUMENT}\n"
        );

        assert_eq!(
            declaration(&source),
            Declaration::Repeated(vec![FIXTURE.to_string(), NO_SUCH_DOCUMENT.to_string()]),
            "both are reported, in the order the file wrote them"
        );
        assert_eq!(
            only(&source).named,
            Some(FIXTURE.to_string()),
            "and the citation took the first"
        );

        // One declaration is not a repeat, and no declaration is not an empty one.
        assert_eq!(
            declaration(&format!("//! §spec {FIXTURE}\n")),
            Declaration::Named(FIXTURE.to_string())
        );
        assert_eq!(declaration("//! §7, and nothing else"), Declaration::Absent);
    }

    #[test]
    fn a_declaration_inside_a_string_literal_is_still_read() {
        // Deliberately not a parser, like `a_citation_inside_a_string_literal_counts`: a header
        // in a string is indistinguishable from one in a comment without reading the language.
        let source = format!("let header = \"§spec {FIXTURE}\";\n// and §8.4, bare\n");
        assert_eq!(only(&source).named, Some(FIXTURE.to_string()));
    }

    #[test]
    fn a_declaration_marker_is_never_itself_a_citation() {
        // A citation is `§` followed by a DIGIT, and `s` is not one, so the declaration marker
        // cannot also be read as a citation.
        assert!(citations(&format!("//! §spec {FIXTURE}\n")).is_empty());
        // The marker must be the whole word: `§specular` is prose, not an accidental match.
        assert_eq!(
            declaration(&format!("//! §specular {FIXTURE}\n")),
            Declaration::Absent
        );
        // A marker with nothing slug-shaped after it declares nothing, so documentation can show
        // the syntax with a placeholder.
        assert_eq!(declaration("//! §spec <slug>\n"), Declaration::Absent);
        assert_eq!(declaration("//! §spec\n"), Declaration::Absent);
        assert_eq!(declaration("//! §spec Workspace\n"), Declaration::Absent);
    }

    #[test]
    fn a_candidate_is_never_a_dash_and_never_a_bare_number() {
        // Refused by shape, not by vocabulary: no slug opens or closes with a hyphen, and none
        // is all digits. A lone `-` is a dash used as punctuation, and `2` is a count. Whether
        // `rule` is a document is the join's business, so it is still a candidate (tested above).
        assert_eq!(only("// §7 - a regra").named, None);
        assert_eq!(only("// §7 -rule").named, None);
        assert_eq!(only("// §7 rule-").named, None);
        assert_eq!(only("// §7 2 vezes").named, None);
    }

    #[test]
    fn a_second_lowercase_letter_means_the_first_was_never_a_suffix() {
        // Two letters mean the first was never a suffix: taking `7a` would name a section no
        // document has, answering wrongly where every other unexpected shape answers less.
        let citation = only("// §7ab");
        assert_eq!(citation.section, "7");
        assert_eq!(citation.named, None);
        // One letter is still a suffix, and a letter followed by a space still ends the number.
        assert_eq!(only("// §7a").section, "7a");
        assert_eq!(only("// §7a rule").section, "7a");
    }

    #[test]
    fn an_item_label_is_not_a_section_number() {
        // `### #1 — …` is decision one of a list, not section one of the document. Reading the
        // `#` markers and the whitespace in a single pass eats the label's own `#` and answers
        // `Some("1")`, a confident wrong anchor on a common input class (decision headings).
        assert_eq!(
            section_number("### #1 — A alçada vive numa **tabela**, não num ficheiro"),
            None
        );
        assert_eq!(section_number("## #11 — O tecto"), None);

        // A real spec can carry both headings a few lines apart; they must not answer the same.
        let real = section_number("## 1. Contexto e problema");
        let item = section_number("### #1 — A alçada vive numa **tabela**, não num ficheiro");
        assert_eq!(real, Some("1".to_string()));
        assert_eq!(item, None);
        assert_ne!(real, item);
    }

    #[test]
    fn the_order_is_lexical_and_that_interleaves_the_deep_sections() {
        // Citations come back in lexical order, so `6.19` sorts before `6.2`: a quirk a reader
        // would read straight past. Every section here is real.
        let source = "// §6.2 §6.19 §6.20 §10 §2";
        let order: Vec<String> = citations(source)
            .into_iter()
            .map(|citation| citation.section)
            .collect();
        assert_eq!(order, ["10", "2", "6.19", "6.2", "6.20"]);
    }

    #[test]
    fn a_spec_heading_gives_up_the_number_it_carries() {
        assert_eq!(
            section_number("## 4.1 Três tipos de decisão"),
            Some("4.1".to_string())
        );
        assert_eq!(
            section_number("### 5.1 Estado derivado"),
            Some("5.1".to_string())
        );
        assert_eq!(
            section_number("4.1 Três tipos de decisão"),
            Some("4.1".to_string())
        );
        assert_eq!(
            section_number("## 0. Decisões fixadas"),
            Some("0".to_string())
        );
        assert_eq!(section_number("## §8.1 A regra"), Some("8.1".to_string()));
        // Each of the four followers, including the one that is nothing at all. A heading that
        // is only its number is still a heading, and `)` and `:` are both in use here.
        assert_eq!(section_number("## 7"), Some("7".to_string()));
        assert_eq!(section_number("## 7) A regra"), Some("7".to_string()));
        assert_eq!(section_number("## 7: A regra"), Some("7".to_string()));
        assert_eq!(section_number("### 6.0a Estado"), Some("6.0a".to_string()));
    }

    #[test]
    fn a_heading_with_no_number_has_no_section_number() {
        // Not a failure and not a heading to skip: a decision extracted from prose that carries
        // no number is still approved and still real, it simply anchors nothing.
        assert_eq!(section_number("## Contrato"), None);
        assert_eq!(
            section_number("### A âncora, e a ambiguidade que tem de morrer"),
            None
        );
        // A date is not a section, and the follower rule is what says so.
        assert_eq!(section_number("## 2026-08-24 mapa do projeto"), None);
    }

    #[test]
    fn a_decision_no_file_cites_is_declared_without_code() {
        // `Silent` is the one state unaffected by whether a citation names its document: if
        // nothing anywhere names the section, there is no ambiguity left to resolve.
        let decisions = [decided(1, SLUGS[0], "## 4.1 Três tipos de decisão", 1)];
        let modules = [module_at("core/src/runs.rs", &[("7", None)])];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(single(&junction).anchor, Anchor::Silent);
        assert!(single(&junction).modules.is_empty());
        assert!(single(&junction).foreign.is_empty());
        assert_eq!(junction.counts.silent, 1);
    }

    #[test]
    fn a_decision_only_a_sidecar_names_is_not_declared_without_code() {
        // Reading *declared, with no code* off a module list that cannot contain Go would report
        // a whole language as absent. The file is named apart from the modules: *something claims
        // this* and *here is what claims it* are different facts.
        let decisions = [decided(1, SLUGS[0], "## 6.4 Vocabulário de nó", 4)];
        let foreign = [foreign_at("sidecars/email/main.go", &[("6.4", None)])];

        let junction = join(&decisions, &[], &foreign, &slugs(), &unrecorded());

        assert_eq!(single(&junction).anchor, Anchor::Ambiguous);
        assert!(
            single(&junction).modules.is_empty(),
            "nothing readable claims it"
        );
        assert_eq!(single(&junction).foreign, ["sidecars/email/main.go"]);
        assert_eq!(junction.counts.silent, 0, "not a decision with no code");
    }

    #[test]
    fn a_decision_cited_without_its_document_is_ambiguous_and_not_confirmed() {
        // A bare `§7` could be any document's: it is shown as ambiguous, never counted confirmed.
        let decisions = [decided(1, SLUGS[1], "## 7. O carimbo", 7)];
        let modules = [module_at("core/src/runs.rs", &[("7", None)])];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(single(&junction).anchor, Anchor::Ambiguous);
        assert_ne!(single(&junction).anchor, Anchor::Declared);
        assert_eq!(single(&junction).modules, ["core/src/runs.rs"]);
        assert_eq!(junction.counts.declared, 0);
        assert_eq!(junction.counts.ambiguous, 1);
    }

    #[test]
    fn a_decision_cited_with_its_document_is_declared() {
        // A citation that names this decision's document is the confirmed shape.
        let decisions = [decided(1, SLUGS[0], "### 6.4 Quatro tipos", 4)];
        let modules = [module_at(
            "core/src/workflows/graph.rs",
            &[("6.4", Some("workspace-de-projeto"))],
        )];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(single(&junction).anchor, Anchor::Declared);
        assert_eq!(single(&junction).modules, ["core/src/workflows/graph.rs"]);
        assert_eq!(junction.counts.declared, 1);
    }

    #[test]
    fn a_file_s_declaration_reaches_anchor_declared_through_the_join() {
        // A reader that parsed the declaration but never lit `Declared` would pass its own
        // tests, so the path to the one state presented as confirmed is asserted end to end.
        let mut spec_slugs = slugs();
        spec_slugs.push(FIXTURE_SPEC.to_owned());
        let decisions = [decided(1, FIXTURE_SPEC, "### 6.4 Quatro tipos", 4)];
        let declared = [module_reading(
            "core/src/workflows/graph.rs",
            &format!(
                "//! §spec {FIXTURE}\n/// four kinds, decided by whoever runs the node — §6.4.\n"
            ),
        )];

        let junction = join(&decisions, &declared, &[], &spec_slugs, &unrecorded());

        assert_eq!(single(&junction).anchor, Anchor::Declared);
        assert_eq!(single(&junction).modules, ["core/src/workflows/graph.rs"]);
        assert_eq!(junction.counts.declared, 1);
        assert_eq!(junction.counts.ambiguous, 0);

        // The same file without its header stays ambiguous: only the header makes it declared.
        let bare = [module_reading(
            "core/src/workflows/graph.rs",
            "/// four kinds, decided by whoever runs the node — §6.4.\n",
        )];
        let before = join(&decisions, &bare, &[], &spec_slugs, &unrecorded());
        assert_eq!(before.counts.declared, 0);
        assert_eq!(single(&before).anchor, Anchor::Ambiguous);
    }

    #[test]
    fn a_declaration_naming_a_document_this_project_does_not_have_changes_nothing() {
        // A typo must not manufacture an `Anchor::Declared`, the only state presented as
        // confirmed. A declared slug is checked by `names_document`, the same function with the
        // same two conditions that judges a citation's own candidate.
        let decisions = [decided(1, SLUGS[0], "### 6.4 Quatro tipos", 4)];
        let declared = [module_reading(
            "core/src/x.rs",
            &format!("//! §spec {NO_SUCH_DOCUMENT}\n/// §6.4, and nothing else\n"),
        )];
        let bare = [module_reading(
            "core/src/x.rs",
            "/// §6.4, and nothing else\n",
        )];

        let junction = join(&decisions, &declared, &[], &slugs(), &unrecorded());

        assert_eq!(
            single(&junction).anchor,
            Anchor::Ambiguous,
            "as bare as it was before anybody typed the header"
        );
        assert_eq!(junction.counts.declared, 0);
        assert_eq!(
            junction.counts,
            join(&decisions, &bare, &[], &slugs(), &unrecorded()).counts,
            "changes nothing means changes nothing, not merely does not confirm"
        );
    }

    #[test]
    fn the_counts_are_unchanged_on_a_repository_where_no_file_declares_anything() {
        // Where no file declares anything the counts must not move. A reader that defaulted
        // something quietly (an empty marker matched, a candidate inherited where the line wrote
        // its own, a slug taken from somewhere other than a header) would shift them.
        let decisions = [
            decided(1, SLUGS[0], "### 6.4 Quatro tipos", 1),
            decided(2, SLUGS[0], "## 4.1 Três tipos", 2),
            decided(3, SLUGS[1], "### 9.2 Persistência", 1),
            decided(4, SLUGS[1], "## Contrato", 2),
        ];
        let sources = [
            (
                "core/src/workflows/graph.rs",
                "//! §6.4 workspace-de-projeto — four kinds\n",
            ),
            (
                "core/src/map/store.rs",
                "//! §9.2, and the shape it keeps\n",
            ),
            (
                "shell/src/ui/Meter.tsx",
                "// a meter, and nothing claims it\n",
            ),
            ("core/src/gate.rs", "// §12, which nobody approved\n"),
        ];
        let modules: Vec<Module> = sources
            .iter()
            .map(|(path, source)| module_reading(path, source))
            .collect();

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(
            junction.counts,
            Counts {
                decisions: 4,
                declared: 1,
                ambiguous: 1,
                silent: 1,
                unnumbered: 1,
                unclaimed: 1,
                unmatched: 1,
            }
        );

        // And the reason, at the resolution a header hides: every citation carries exactly what
        // its own line wrote, and a bare one stays bare.
        assert_eq!(
            modules[0].cites,
            cited(&[("6.4", Some("workspace-de-projeto"))])
        );
        assert_eq!(modules[1].cites, cited(&[("9.2", None)]));
        assert!(modules[2].cites.is_empty());
        assert_eq!(modules[3].cites, cited(&[("12", None)]));
    }

    #[test]
    fn a_heading_with_no_number_is_unnumbered_and_not_a_claim_about_code() {
        // `Silent` would be a report on a search, and no search ran: there was no number to look
        // for. The decision is approved and real; it simply anchors nothing, and the map says so
        // in its own word rather than borrowing one that means something nobody measured.
        let decisions = [decided(1, SLUGS[1], "## Contrato", 9)];
        let modules = [module_at("core/src/http.rs", &[("9.1", None)])];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(single(&junction).anchor, Anchor::Unnumbered);
        assert_ne!(single(&junction).anchor, Anchor::Silent);
        assert!(single(&junction).modules.is_empty());
        assert!(single(&junction).foreign.is_empty());
        assert_eq!(junction.counts.unnumbered, 1);
        assert_eq!(junction.counts.silent, 0);
        // And the module it could not be matched against is not lost with it.
        assert_eq!(junction.unmatched, ["core/src/http.rs"]);
    }

    #[test]
    fn a_module_citing_nothing_is_code_nobody_asked_for() {
        // A module naming no section is code nobody asked for.
        let modules = [module_at("shell/src/ui/Meter.tsx", &[])];

        let junction = join(&[], &modules, &[], &slugs(), &unrecorded());

        assert_eq!(junction.unclaimed, ["shell/src/ui/Meter.tsx"]);
        assert!(junction.unmatched.is_empty());
        assert_eq!(junction.counts.unclaimed, 1);
    }

    #[test]
    fn a_module_whose_only_citation_comes_from_its_test_is_not_unclaimed() {
        // `declares` is `source.contains('§')` — the file's OWN gesture. `cites` folds in the test
        // sibling's citations, so four real modules (`Fleet.tsx`, `Home.tsx`, `Workspace.tsx`,
        // `priority.ts`) are `declares: false` with a non-empty `cites`. *Code nobody asked for*
        // means nothing claims this module, and a module whose test names what it proves is
        // claimed.
        let module = Module {
            path: "shell/src/pages/Fleet.tsx".to_owned(),
            reader: Reader::Typescript,
            declares: false,
            cites: cited(&[("9.2", None)]),
            spec: None,
            tested: true,
        };

        let junction = join(&[], &[module], &[], &slugs(), &unrecorded());

        assert!(junction.unclaimed.is_empty());
        assert_eq!(junction.unmatched, ["shell/src/pages/Fleet.tsx"]);
    }

    #[test]
    fn a_module_citing_a_section_nobody_approved_is_neither_orphan_nor_matched() {
        // Not *code nobody asked for*, since somebody wrote down a purpose, and not matched
        // either, since no approved decision names that section.
        let decisions = [decided(1, SLUGS[0], "## 4.1 Três tipos", 1)];
        let modules = [module_at("core/src/gate.rs", &[("12", None)])];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert!(junction.unclaimed.is_empty());
        assert_eq!(junction.unmatched, ["core/src/gate.rs"]);
        assert!(single(&junction).modules.is_empty());
        assert_eq!(single(&junction).anchor, Anchor::Silent);
    }

    #[test]
    fn an_english_word_after_the_number_is_not_a_document() {
        // `approval-pause` is hyphenated but an English phrase, not a document. A candidate
        // refused here is not evidence thrown away: the section is still cited, just bare.
        assert!(!names_document("rule", SLUGS[0]));
        assert!(!names_document("approval-pause", SLUGS[0]));
        assert!(!names_document("approval-pause", SLUGS[1]));

        let decisions = [decided(1, SLUGS[1], "### 8.4 A pausa", 8)];
        let modules = [module_at(
            "core/src/runs.rs",
            &[("8.4", Some("approval-pause"))],
        )];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(
            single(&junction).anchor,
            Anchor::Ambiguous,
            "a candidate that is no document leaves a bare section citation, not nothing"
        );
        assert_eq!(single(&junction).modules, ["core/src/runs.rs"]);
    }

    #[test]
    fn a_one_segment_candidate_is_never_a_document() {
        // The first of the two conditions, and it is what keeps English out. `design` is a segment
        // of many slugs, so a lone segment would match nearly all of them.
        assert!(!names_document("design", SLUGS[0]));
        assert!(!names_document("de", SLUGS[0]));
        assert!(!names_document("workspace", SLUGS[0]));
        assert!(!names_document("projeto", SLUGS[1]));
    }

    #[test]
    fn the_document_match_must_be_contiguous() {
        // The second condition. A run is contiguous or it is nothing: `workspace-projeto` names
        // segments the slug has, in order, with one missing between them — and a rule that
        // accepted it would accept any two words the document happens to contain.
        assert!(names_document(
            "workspace-de-projeto",
            "2026-08-22-workspace-de-projeto-design"
        ));
        assert!(!names_document(
            "workspace-projeto",
            "2026-08-22-workspace-de-projeto-design"
        ));
        assert!(!names_document(
            "projeto-de-workspace",
            "2026-08-22-workspace-de-projeto-design"
        ));
        // A run shorter than the whole slug still matches, and that is the accepted looseness:
        // an abbreviation the document's own header might write.
        assert!(names_document("mapa-do-projeto", SLUGS[1]));
        assert!(!names_document("mapa-do-projeto", SLUGS[0]));
    }

    #[test]
    fn a_section_named_twice_in_one_file_lists_that_file_once() {
        // `citations` dedups by the whole citation and not by section, deliberately: collapsing by
        // section would mean choosing which trailing candidate survives, and the discarded one
        // could have been the slug. A file can therefore come back with two citations of one
        let decisions = [decided(1, SLUGS[1], "### 9.2 Persistência", 9)];
        let modules = [module_at(
            "shell/src/pages/Fleet.tsx",
            &[("9.2", Some("risk")), ("9.2", Some("spike"))],
        )];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(single(&junction).modules, ["shell/src/pages/Fleet.tsx"]);
        assert_eq!(single(&junction).anchor, Anchor::Ambiguous);
        assert!(junction.unmatched.is_empty());
    }

    #[test]
    fn two_decisions_naming_the_same_section_both_get_the_same_modules() {
        // One section can hold several decisions. Each is anchored on its own and neither
        // consumes the evidence.
        let decisions = [
            decided(1, SLUGS[1], "### 9.2 Persistência", 9),
            decided(2, SLUGS[1], "### 9.2 Persistência", 10),
        ];
        let modules = [module_at("core/src/map/store.rs", &[("9.2", None)])];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(junction.decisions.len(), 2);
        assert_eq!(junction.decisions[0].modules, ["core/src/map/store.rs"]);
        assert_eq!(junction.decisions[0].modules, junction.decisions[1].modules);
        assert!(junction.unmatched.is_empty(), "matched once is matched");
        assert_eq!(junction.counts.ambiguous, 2);
    }

    #[test]
    fn a_citation_naming_another_spec_is_not_evidence_for_this_one() {
        // The candidate names a document this project really has, and it is not this decision's,
        // so the answer is the sound one: nothing claims it.
        let decisions = [decided(1, SLUGS[0], "### 6.4 Quatro tipos", 4)];
        let modules = [module_at(
            "core/src/x.rs",
            &[("6.4", Some("mapa-do-projeto"))],
        )];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        assert_eq!(single(&junction).anchor, Anchor::Silent);
        assert!(single(&junction).modules.is_empty());
        assert_eq!(junction.unmatched, ["core/src/x.rs"]);

        // The contrast that makes the rule worth having: a candidate that is no document at all
        // does not disqualify its citation, it just leaves it bare.
        let prose = [module_at("core/src/x.rs", &[("6.4", Some("rule"))])];
        let bare = join(&decisions, &prose, &[], &slugs(), &unrecorded());
        assert_eq!(single(&bare).anchor, Anchor::Ambiguous);
    }

    #[test]
    fn the_order_is_by_spec_then_ordinal_and_every_path_list_is_sorted() {
        // Recency (by the anchor code's last change) needs git, so it lives in `map_recency` and
        // is applied by both readers. Pinned here is the fallback order on a tie: spec, ordinal,
        // then id, with every path list sorted, so two readings of the same project agree.
        let decisions = [
            decided(3, SLUGS[1], "## 7. O carimbo", 2),
            decided(1, SLUGS[1], "## 7. O carimbo", 1),
            decided(2, SLUGS[0], "## 7. O carimbo", 9),
        ];
        let modules = [
            module_at("shell/src/ui/Meter.tsx", &[]),
            module_at("core/src/gate.rs", &[]),
            module_at("shell/src/pages/Fleet.tsx", &[("7", None)]),
            module_at("core/src/runs.rs", &[("7", None)]),
            module_at("shell/src/zz.ts", &[("99", None)]),
            module_at("core/src/aa.rs", &[("99", None)]),
        ];

        let junction = join(&decisions, &modules, &[], &slugs(), &unrecorded());

        let order: Vec<i64> = junction.decisions.iter().map(|d| d.decision_id).collect();
        assert_eq!(order, [2, 1, 3], "spec_slug, then ordinal");
        let numbers: Vec<i64> = junction.decisions.iter().map(|d| d.ordinal).collect();
        assert_eq!(
            numbers,
            [9, 1, 2],
            "the number the owner read travels with the line"
        );
        assert_eq!(
            junction.decisions[0].modules,
            ["core/src/runs.rs", "shell/src/pages/Fleet.tsx"]
        );
        assert_eq!(
            junction.unclaimed,
            ["core/src/gate.rs", "shell/src/ui/Meter.tsx"]
        );
        assert_eq!(junction.unmatched, ["core/src/aa.rs", "shell/src/zz.ts"]);

        // The id is the third key and not decoration: two decisions of one spec can both hold
        // ordinal 1 and both be approved, and without the tiebreak their order would be whatever
        // the caller's query handed over. Given in reverse, they come back in id order.
        let tied = [
            decided(8, SLUGS[0], "## 7. O carimbo", 1),
            decided(5, SLUGS[0], "## 7. O carimbo", 1),
        ];
        let broken: Vec<i64> = join(&tied, &[], &[], &slugs(), &unrecorded())
            .decisions
            .iter()
            .map(|anchored| anchored.decision_id)
            .collect();
        assert_eq!(broken, [5, 8]);
    }

    #[test]
    fn the_counts_account_for_every_decision_and_every_module() {
        // The load-bearing one: every decision is in one of four states and every module in one
        // of three places, or the header's numbers do not add up and the map is dropping rows.
        let decisions = [
            decided(1, SLUGS[0], "### 6.4 Quatro tipos", 1),
            decided(2, SLUGS[0], "## 4.1 Três tipos", 2),
            decided(3, SLUGS[1], "### 9.2 Persistência", 1),
            decided(4, SLUGS[1], "## Contrato", 2),
            decided(5, SLUGS[1], "### 9.3 Módulos", 3),
        ];
        let modules = [
            module_at(
                "core/src/workflows/graph.rs",
                &[("6.4", Some("workspace-de-projeto"))],
            ),
            module_at("core/src/map/store.rs", &[("9.2", None)]),
            module_at("shell/src/ui/Meter.tsx", &[]),
            module_at("core/src/gate.rs", &[("12", None)]),
            module_at("core/src/http.rs", &[("9.1", None)]),
        ];
        let foreign = [foreign_at("sidecars/echo/main.go", &[("9.3", None)])];

        let junction = join(&decisions, &modules, &foreign, &slugs(), &unrecorded());
        let counts = &junction.counts;

        assert_eq!(counts.decisions, decisions.len());
        assert_eq!(
            counts.declared + counts.ambiguous + counts.silent + counts.unnumbered,
            junction.decisions.len(),
            "four states and no fifth place to fall through: {:?}",
            junction.decisions
        );
        assert_eq!(counts.declared, 1);
        assert_eq!(counts.ambiguous, 2, "§9.2 by a module, §9.3 by a sidecar");
        assert_eq!(counts.silent, 1);
        assert_eq!(counts.unnumbered, 1);

        assert_eq!(counts.unclaimed, junction.unclaimed.len());
        assert_eq!(counts.unmatched, junction.unmatched.len());

        for module in &modules {
            let orphan = junction.unclaimed.contains(&module.path);
            let unmatched = junction.unmatched.contains(&module.path);
            let matched = junction
                .decisions
                .iter()
                .any(|anchored| anchored.modules.contains(&module.path));
            let places = usize::from(orphan) + usize::from(unmatched) + usize::from(matched);
            assert_eq!(
                places, 1,
                "{} is in {places} places, not one (orphan {orphan}, unmatched {unmatched}, matched {matched})",
                module.path
            );
        }

        // The sidecar is accounted for too, in the one list that can hold it.
        assert!(junction.decisions.iter().any(|anchored| {
            anchored
                .foreign
                .contains(&"sidecars/echo/main.go".to_owned())
        }));
    }
}
