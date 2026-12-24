//! Initialism re-ranking for fuzzy file search.
//!
//! Developers name subsystems by acronym constantly — `LRS`, `SSO`, `LTI`,
//! `KPI`, `2FA`, `API` — and then search for them that way. The fuzzy matcher
//! scores a subsequence match, which treats every placement of those letters
//! alike, so a file whose name *starts* with the acronym can rank below one
//! where the same letters appear later (`LRS` ranked
//! `ShowMoreLabelRendererSettings` above `LedgerRecordStoreService`).
//!
//! This is a re-rank over the pool fff already returned, not a replacement
//! matcher: fff stays pinned and keeps deciding *what* matches, while this
//! decides which of its matches a human meant.

/// How a candidate's word-initial letters line up with the query.
///
/// Ordered best first, so a sort on this value alone is the ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InitialismRank {
    /// The query is a prefix of the candidate's initials: `LRS` against
    /// `LedgerRecordStoreService` (l-r-s-s). The acronym names the thing.
    Leading = 0,
    /// The query is a run of consecutive initials starting somewhere inside:
    /// `LRS` against `ShowMoreLabelRendererSettings` (s-m-**l-r-s**). A real
    /// match, but the acronym names only part of the thing.
    Interior = 1,
    /// No initialism relationship; fff's own order decides.
    None = 2,
}

/// Longest query this treats as an acronym.
///
/// Beyond this a query is a word, not an initialism, and boosting it would
/// rank on an accident. A longer query still matches normally through fff.
const MAX_INITIALISM_LEN: usize = 8;

/// Whether a query is shaped like an acronym at all.
///
/// Capitals are the gate. Accepting any short alphanumeric query treated
/// ordinary prose as an initialism: `user` matched the initials of
/// `UpdateSettingsEventRunner` (U-S-E-R) and took a leading-tier bonus, while
/// `User.cs` - the file actually named - earned none. Developers write acronyms
/// in capitals (`LRS`, `SSO`, `LTI`, `KPI`, `2FA`, `API`), so requiring them
/// keeps the boost off word searches entirely. Digits are allowed so `2FA`
/// qualifies; a separator means the query is already a path or qualified name.
///
/// Public because the server pages deeper for these queries: only an
/// acronym-shaped query can have its ranking rewritten by a later page.
pub fn is_acronym_shaped(query: &str) -> bool {
    let len = query.chars().count();
    (2..=MAX_INITIALISM_LEN).contains(&len)
        && query.chars().all(|c| c.is_ascii_alphanumeric())
        && query.chars().any(|c| c.is_ascii_alphabetic())
        && query
            .chars()
            .filter(char::is_ascii_alphabetic)
            .all(|c| c.is_ascii_uppercase())
}

fn is_separator(c: char) -> bool {
    matches!(c, '_' | '-' | '.' | '/' | '\\' | ' ')
}

/// Whether `current` begins a new word after `previous`.
///
/// The single rule `initials` and the run matcher share, so "where a word
/// starts" cannot come to mean two different things.
fn starts_word(previous: Option<char>, current: char, next: Option<char>) -> bool {
    match previous {
        // First character of the name, or the first after a separator.
        None => true,
        Some(p) if is_separator(p) => true,
        Some(p) => {
            // A CamelCase hump.
            (!p.is_uppercase() && current.is_uppercase())
                // Where an all-caps run runs straight into a CamelCase word: the
                // H of XMLHttpRequest, uppercase between an uppercase and a
                // lowercase. Without it the initials were "xr", so XHR - the name
                // that subsystem actually goes by - earned nothing, while an
                // incidental XylophoneHandlerRenderer took the leading bonus. The
                // run matcher cannot cover this one: X, H and R are not adjacent.
                || (p.is_uppercase()
                    && current.is_uppercase()
                    && next.is_some_and(char::is_lowercase))
                // Either direction of a digit boundary, so `oauth2Client` is o-2-c.
                || (p.is_ascii_digit() != current.is_ascii_digit())
        }
    }
}

/// Whether a word starts at byte offset `at`, which must be a char boundary.
fn is_word_start_at(name: &str, at: usize) -> bool {
    let mut rest = name[at..].chars();
    let Some(current) = rest.next() else {
        return false;
    };
    starts_word(name[..at].chars().next_back(), current, rest.next())
}

/// Whether the run ending at byte offset `at` is complete there.
///
/// Deliberately not `is_word_start_at`. In `APIClient` the run ends at `C`, yet
/// `C` starts no word under the CamelCase rule — one capital after another is
/// just more of the same hump, which is why `initials` collapses the whole name
/// to `a`. Two things have to be excluded instead:
///
/// - a run dissolving into a longer lowercase word: `apiece` is not `API`.
/// - a run that is only the front of a longer all-caps token: `APIARY` is not
///   `API` either. A capital alone does not end the run — `A` is simply more of
///   `APIARY` — so it counts only when a lowercase letter follows it, which is
///   what makes the `C` of `APIClient` the start of `Client`.
fn ends_run_at(name: &str, at: usize) -> bool {
    let mut rest = name[at..].chars();
    match rest.next() {
        None => true,
        Some(c) if is_separator(c) || c.is_ascii_digit() => true,
        Some(c) if c.is_uppercase() => rest.next().is_some_and(char::is_lowercase),
        Some(_) => false,
    }
}

/// Byte offsets where `needle` occurs in `name`, compared ASCII-case-insensitively.
///
/// Offsets index `name` itself. Matching an ASCII needle byte-wise means every
/// matched byte is ASCII, so both ends land on char boundaries and the slices
/// below are safe. Searching a lowercased *copy* is not: `İ` lowercases to two
/// characters, so an offset found in the copy can land mid-character in the
/// original — a panic, not a wrong answer.
fn ascii_ci_matches<'a>(name: &'a str, needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let bytes = name.as_bytes();
    let last = (bytes.len() + 1).saturating_sub(needle.len());
    (0..last).filter(move |&at| {
        bytes[at..at + needle.len()]
            .iter()
            .zip(needle)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

/// The word-initial letters of a name, lowercased.
///
/// A word starts at a CamelCase hump, after a separator (`_ - . / \` or a
/// space), or at the first digit of a run. `LedgerRecordStoreService` yields
/// `lrss`; `reset_password_logic` yields `rpl`; `oauth2Client` yields `o2c`.
pub fn initials(name: &str) -> String {
    // Collected so the rule can look one character ahead: an uppercase letter
    // between an uppercase and a lowercase starts a word, and that is only
    // knowable with the next character in hand.
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    let mut previous: Option<char> = None;

    for (index, &current) in chars.iter().enumerate() {
        if is_separator(current) {
            previous = Some(current);
            continue;
        }

        if starts_word(previous, current, chars.get(index + 1).copied()) {
            out.extend(current.to_lowercase());
        }
        previous = Some(current);
    }

    out
}

/// The candidate names worth testing for one path.
///
/// The file stem is the obvious one. The last dot-separated segment matters
/// too, because a qualified file name buries the meaningful part:
/// `Initech.Services.LedgerRecordStoreService` has initials `islrss`,
/// where `LRS` is only an interior run — but the segment that actually names
/// the subsystem starts with it.
fn candidate_names(path: &str) -> Vec<&str> {
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    // Trim one extension, keeping inner dots for the segment split below.
    let stem = match file_name.rfind('.') {
        Some(dot) if dot > 0 => &file_name[..dot],
        _ => file_name,
    };

    let mut names = vec![stem];
    if let Some(last_segment) = stem.rsplit('.').next()
        && last_segment != stem
        && !last_segment.is_empty()
    {
        names.push(last_segment);
    }
    names
}

/// Rank one candidate path against a query.
pub fn rank(query: &str, path: &str) -> InitialismRank {
    if !is_acronym_shaped(query) {
        return InitialismRank::None;
    }
    let needle: String = query.to_lowercase();

    let bytes = query.as_bytes();

    let mut best = InitialismRank::None;
    for name in candidate_names(path) {
        // The acronym written out as a run: APIClient, SSOHandler, 2FA,
        // legacy_api_client. The word-initial walk cannot see these — an
        // uppercase letter after another uppercase letter starts no word, so
        // APIClient collapses to "a" and API earned nothing at all.
        //
        // Every occurrence is tested, not just the first. In CapitalAPIClient
        // the first "api" sits inside "Capital" and is correctly rejected; the
        // real run before "Client" is the one that counts, and stopping at the
        // first hit would have missed it.
        //
        // Requiring a word start is what keeps the "API" inside CAPITAL from
        // scoring. It also declines HTTPAPIClient: inside an unbroken run of
        // capitals nothing marks where one acronym stops and the next begins,
        // so a coincidence is indistinguishable from a real hit. Missing that
        // name costs a rank; matching CAPITAL reintroduces the noise this
        // whole gate exists to remove.
        for at in ascii_ci_matches(name, bytes) {
            if !is_word_start_at(name, at) || !ends_run_at(name, at + bytes.len()) {
                continue;
            }
            if at == 0 {
                return InitialismRank::Leading;
            }
            best = InitialismRank::Interior;
        }

        let letters = initials(name);
        if letters.starts_with(&needle) {
            return InitialismRank::Leading;
        }
        if letters.contains(&needle) {
            best = InitialismRank::Interior;
        }
    }
    best
}

/// Score added for a candidate the acronym names outright.
const BONUS_LEADING: i32 = 2_000;
/// Score added for a candidate whose initials contain the acronym as a run.
const BONUS_INTERIOR: i32 = 1_000;

/// The score to add to a candidate so the ranking reflects its initialism.
///
/// A bonus rather than a re-sort, so the returned order and the reported score
/// stay consistent: a caller that sorts by `score` reproduces the order it was
/// given. Both tiers dominate the raw fuzzy score, which sits in the tens, so
/// the acronym decides the ordering and fff's score breaks ties within a tier.
pub fn score_bonus(query: &str, path: &str) -> i32 {
    match rank(query, path) {
        InitialismRank::Leading => BONUS_LEADING,
        InitialismRank::Interior => BONUS_INTERIOR,
        InitialismRank::None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_split_on_humps_separators_and_digits() {
        assert_eq!(initials("LedgerRecordStoreService"), "lrss");
        assert_eq!(initials("ShowMoreLabelRendererSettings"), "smlrs");
        assert_eq!(initials("reset_password_logic"), "rpl");
        assert_eq!(initials("two-factor-auth"), "tfa");
        assert_eq!(initials("oauth2Client"), "o2c");
        assert_eq!(initials("single"), "s");
    }

    /// The reported case. `LRS` is the exact initialism of `LedgerRecordStore`
    /// and lost to a file where the same letters are an interior run.
    #[test]
    fn the_subsystem_the_acronym_names_outranks_an_interior_run() {
        let project =
            "Initech/Services/LedgerRecordStore/Initech.Services.LedgerRecordStoreService.csproj";
        let renderer = "Initech/Web/TypeScript/Models/NoticeBoard/ShowMoreLabelRendererSettings.cs";

        assert_eq!(rank("LRS", project), InitialismRank::Leading);
        assert_eq!(rank("LRS", renderer), InitialismRank::Interior);
        assert!(InitialismRank::Leading < InitialismRank::Interior);
    }

    /// The whole reported result set, ordered by score the way the engine does.
    #[test]
    fn the_reported_result_set_puts_the_named_subsystem_first() {
        // fff's own scores, from the fixture that reproduces the issue.
        let mut ranked = vec![
            (
                "Initech/Web/TypeScript/Models/NoticeBoard/ShowMoreLabelRendererSettings.cs",
                79,
            ),
            ("Initech/Web/Utils/IUserActivityTrackerSettings.cs", 75),
            (
                "Initech/Web/Utils/UserActivityTrackerScriptInitializer.cs",
                75,
            ),
            (
                "Initech/Services/LedgerRecordStore/Initech.Services.LedgerRecordStoreService.csproj",
                70,
            ),
            (
                "Initech/Web/Areas/Administration/LedgerRecordStore/ReportServiceLogic.cs",
                69,
            ),
        ];
        for entry in &mut ranked {
            entry.1 += score_bonus("LRS", entry.0);
        }
        ranked.sort_by_key(|(_, score)| std::cmp::Reverse(*score));

        assert!(
            ranked[0].0.ends_with("LedgerRecordStoreService.csproj"),
            "the subsystem LRS names must rank first, got {:?}",
            ranked[0]
        );
        assert!(ranked[1].0.ends_with("ShowMoreLabelRendererSettings.cs"));
        // Score stays consistent with order, so a caller may sort by it.
        assert!(ranked.windows(2).all(|w| w[0].1 >= w[1].1));
    }

    #[test]
    fn a_word_query_is_left_alone() {
        // Not acronym-shaped, so fff's order stands untouched: every bonus is
        // zero and the stable sort by score is a no-op.
        assert_eq!(score_bonus("ledgerrecords", "b/LedgerRecordStore.cs"), 0);
        assert_eq!(score_bonus("ledgerrecords", "a/Zebra.cs"), 0);
    }

    #[test]
    fn a_query_with_no_initialism_match_scores_no_bonus() {
        assert_eq!(score_bonus("QQQ", "a/Zebra.cs"), 0);
        assert_eq!(score_bonus("QQQ", "b/Yak.cs"), 0);
    }

    #[test]
    fn digits_participate_so_2fa_finds_its_subsystem() {
        assert_eq!(rank("2FA", "src/2FactorAuth.cs"), InitialismRank::Leading);
    }

    /// Every acronym the issue names, written the way it appears in real file
    /// names. The word-initial walk alone cannot see these: an uppercase letter
    /// after another uppercase letter starts no word, so `APIClient` collapsed
    /// to `"a"` and API, SSO, LTI and 2FA all earned nothing.
    #[test]
    fn an_acronym_written_as_an_all_caps_run_is_recognised() {
        for (query, path) in [
            ("API", "src/APIClient.cs"),
            ("SSO", "src/SSOHandler.cs"),
            ("LTI", "src/LTIProvider.cs"),
            ("KPI", "src/KPIDashboard.cs"),
            ("2FA", "src/2FA.cs"),
            ("LRS", "src/LRS.csproj"),
        ] {
            assert_eq!(
                rank(query, path),
                InitialismRank::Leading,
                "{query} should name {path}"
            );
        }

        // A run further in is a real but weaker match.
        assert_eq!(
            rank("API", "src/LegacyAPIClient.cs"),
            InitialismRank::Interior
        );
    }

    /// An ordinary word query must not be treated as an initialism.
    ///
    /// `user` matches the initials of `UpdateSettingsEventRunner` (U-S-E-R), so
    /// the loose gate gave that file a leading-tier bonus while `User.cs` - the
    /// file actually named - earned none. Capitals are now the gate.
    #[test]
    fn an_ordinary_word_query_earns_no_bonus_anywhere() {
        for query in ["user", "login", "Login", "handler"] {
            assert_eq!(
                score_bonus(query, "src/UpdateSettingsEventRunner.cs"),
                0,
                "{query} must not be read as an acronym"
            );
            assert_eq!(score_bonus(query, "src/User.cs"), 0);
        }
        // The acronym spelling of the same letters still works.
        assert_eq!(
            rank("USER", "src/UpdateSettingsEventRunner.cs"),
            InitialismRank::Leading
        );
    }

    /// An acronym that runs straight into a CamelCase word is still an acronym.
    ///
    /// `XMLHttpRequest` collapsed to `xr`, so `XHR` - what that subsystem is
    /// actually called - earned nothing while an incidental
    /// `XylophoneHandlerRenderer` took the leading bonus. The run matcher cannot
    /// cover it either: X, H and R are not adjacent in the name.
    #[test]
    fn an_acronym_running_into_a_camel_case_word_keeps_its_initials() {
        assert_eq!(initials("XMLHttpRequest"), "xhr");
        assert_eq!(initials("HTTPServerFactory"), "hsf");
        assert_eq!(initials("IOStreamReader"), "isr");

        assert_eq!(
            rank("XHR", "src/XMLHttpRequest.ts"),
            InitialismRank::Leading
        );
        assert_eq!(
            rank("XHR", "src/XylophoneHandlerRenderer.cs"),
            InitialismRank::Leading,
            "still a real initialism match; it is no longer the only one"
        );

        // The all-caps run stays intact when nothing lowercase follows it.
        assert_eq!(initials("LRS"), "l");
        assert_eq!(initials("XML"), "x");
    }

    /// A run written in lowercase between separators is the same acronym.
    ///
    /// `legacy_api_client` is how the same subsystem is spelled in Rust, Python
    /// and Go. Matching only capitals would have limited the whole feature to
    /// CamelCase languages.
    #[test]
    fn a_lowercase_run_between_separators_counts() {
        for path in [
            "src/legacy_api_client.rs",
            "src/legacy-api-client.ts",
            "src/legacy.api.client.py",
        ] {
            assert_eq!(
                rank("API", path),
                InitialismRank::Interior,
                "{path} contains the api run"
            );
        }

        // Leading in the name, not merely present in it.
        assert_eq!(rank("API", "src/api_client.rs"), InitialismRank::Leading);
    }

    /// The letters must form a word, not merely appear in one.
    #[test]
    fn letters_buried_inside_a_word_earn_nothing() {
        for (query, path) in [
            // "API" sits inside CAPITAL, and inside an unbroken run of capitals
            // nothing says where one acronym would end and the next begin.
            ("API", "src/CAPITAL.cs"),
            ("API", "src/Capital.cs"),
            // The run dissolves into a longer lowercase word.
            ("API", "src/apiece.rs"),
            ("SSO", "src/lasso_tool.rs"),
            // Only the front of a longer all-caps token. A capital alone does
            // not end a run - the A of APIARY is more of APIARY - so it counts
            // only when a lowercase letter follows, as in APIClient.
            ("API", "src/APIARY.md"),
            ("SSO", "src/SSOT.cs"),
            ("LRS", "src/LRSX.cs"),
        ] {
            assert_eq!(
                rank(query, path),
                InitialismRank::None,
                "{query} must not match {path}"
            );
        }
    }

    /// Ranking must test every occurrence, not stop at the first.
    ///
    /// In `CapitalAPIClient` the first `api` is buried inside `Capital`; the
    /// real run sits further along. Checking only the first hit reported None.
    #[test]
    fn a_later_occurrence_still_counts() {
        assert_eq!(
            rank("API", "src/CapitalAPIClient.cs"),
            InitialismRank::Interior
        );
        assert_eq!(
            rank("SSO", "src/lasso_sso_bridge.rs"),
            InitialismRank::Interior
        );
    }

    /// Non-ASCII names must not panic.
    ///
    /// Ranking once searched a lowercased copy of the name and then sliced the
    /// original at the offset it found. `İ` lowercases to two characters, so
    /// that offset could land mid-character - a panic, not a wrong answer.
    #[test]
    fn a_multi_byte_name_is_ranked_without_panicking() {
        for path in [
            "src/İstanbulAPIClient.cs",
            "src/ÅngströmAPI.cs",
            "src/日本語API.cs",
            "src/naïve_api_client.rs",
            "src/İİİ.cs",
        ] {
            let _ = rank("API", path);
        }
        assert_eq!(
            rank("API", "src/İstanbulAPIClient.cs"),
            InitialismRank::Interior
        );
    }
}
