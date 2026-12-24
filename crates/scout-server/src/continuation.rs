//! Continuation tokens for an exhaustive scan cut short by its time budget.
//!
//! A scan that runs out of budget covers a *sorted prefix* of the scope. Before
//! this, that work was thrown away: the caller was told to narrow the scope —
//! which needs knowing where the answer is, the very thing the search was for —
//! or to re-run, which starts from the beginning.
//!
//! A token names the first unsearched file, so the next call resumes there.
//! The scope is walked in sorted order, so "resume at path P" is exact: no file
//! is searched twice and none is skipped.
//!
//! **Only where the stop names an unsearched file.** The lexical strict scans
//! stop at the top of their loop, so `stop.at` is the first file nobody
//! finished and resuming there is precise. One other shape is not: the
//! structural and symbols tiers re-check the deadline *after* parsing and
//! walking a file, because one large file can exhaust the budget alone. That
//! stop names a fully-searched file, so a resumed leg would return its matches
//! twice.
//!
//! It gets no token. Issuing one only where resumption is exact is the whole
//! reason the accumulated legs add up.
//!
//! A match cap was once a third shape, and the awkward one: it stopped inside a
//! file that *was* searched, so resuming at it double-counted and resuming after
//! it dropped the matches past the cap within that file. The cap is gone —
//! exhaustive scans count every match they find — so the case cannot arise.
//!
//! Two more cases are withheld at the call site (`tools.rs`), for the same
//! reason — a token whose legs do not add up is worse than none:
//!
//! - a leg that returned fewer matches than the files it scanned produced. The
//!   next leg starts *after* that prefix, so those matches become unreachable.
//! - a resume that finished nothing, stopping again at the file it began at.
//!   Re-encoding that stop hands back the token just used, and a caller
//!   following the guidance loops on one file forever.
//!
//! The token binds everything that decides what a resumed scan would read, so a
//! resume that would answer a different question is refused rather than served:
//! a changed query, a changed scope, or an index whose membership moved under
//! it. The digest covers the stamp and the resume path too, so a token edited
//! after issue is refused rather than resumed from wherever it now points.

/// FNV-1a, so the fingerprint is identical across builds and platforms.
/// `DefaultHasher` is explicitly not stable across releases, and a token that
/// silently stopped matching after an upgrade would be a correctness bug.
fn fingerprint(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // Separator, so ["ab","c"] and ["a","bc"] cannot collide.
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Everything that decides which files a resumed scan would read, and how.
pub struct ScanIdentity<'a> {
    /// The server run that issued the token, and the workspace it served.
    ///
    /// The stamp is built from counters that restart at zero, so without this a
    /// token issued before a restart validates cleanly against a fresh server -
    /// or against a different workspace at the same counters - and the resume
    /// partitions a scope the token never described.
    pub session: &'a str,
    pub target: &'a str,
    /// The tier that actually ran, not the requested one. `target: auto` can
    /// route to an exhaustive content scan while the semantic tier is warming
    /// and to semantic once it is ready - the raw target hashes the same both
    /// times, so a token would be accepted by a route that ignores the scope
    /// and answers over everything.
    pub route: &'a str,
    pub query: &'a str,
    pub match_mode: &'a str,
    pub case: &'a str,
    pub path_prefix: Option<&'a str>,
    pub globs: &'a [String],
    pub languages: &'a [String],
}

impl ScanIdentity<'_> {
    /// Covers the stamp and the resume path as well as the search itself.
    ///
    /// Everything the token carries has to be under the digest, or the parts
    /// outside it are editable. With only the search hashed, a stale token could
    /// have its stamp text rewritten to the current one and be accepted, and an
    /// issued token could have its trailing path replaced with any other — and
    /// `remaining` would then partition at that arbitrary point, skipping or
    /// repeating files rather than refusing.
    fn digest(&self, stamp: IndexStamp, resume_at: &str, content: &str) -> u64 {
        let globs = self.globs.join("\u{1}");
        let languages = self.languages.join("\u{1}");
        let stamp = format!(
            "{}.{}.{}",
            stamp.revision, stamp.applied_batches, stamp.offered
        );
        fingerprint(&[
            self.session,
            self.target,
            self.route,
            self.query,
            self.match_mode,
            self.case,
            self.path_prefix.unwrap_or(""),
            &globs,
            &languages,
            &stamp,
            resume_at,
            content,
        ])
    }
}

const VERSION: &str = "v2";

/// Build the token a partial scan hands back.
///
/// `resume_at` is the first unsearched path, so the next scan starts *at* it.
pub fn encode(
    identity: &ScanIdentity,
    stamp: IndexStamp,
    resume_at: &str,
    content: &str,
) -> String {
    format!(
        "{VERSION}:{}.{}.{}:{:016x}:{content}:{resume_at}",
        stamp.revision,
        stamp.applied_batches,
        stamp.offered,
        identity.digest(stamp, resume_at, content)
    )
}

/// The index state a token is pinned to.
///
/// `revision` alone is not enough: it bumps only when membership changes, so a
/// content edit to an already-indexed file leaves it untouched while the strict
/// scans - which read from disk - would see that edit. `applied_batches` counts
/// every applied batch, so any watched change invalidates the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexStamp {
    pub revision: u64,
    pub applied_batches: u64,
    /// Watcher events accepted, queued or applied.
    ///
    /// `applied_batches` only moves once the debounce window closes. In the gap
    /// between an edit and its apply the index is unchanged but already stale, and
    /// a token watching applies alone is content throughout - long enough for a
    /// resumed scan to finish and claim exhaustive over a file that edit touched.
    pub offered: u64,
}

/// Why a token cannot be used for this call.
pub enum ContinuationError {
    Malformed,
    /// The workspace changed, so the sorted scope this token indexes into is
    /// not the one it was made from.
    IndexMoved {
        token: IndexStamp,
        current: IndexStamp,
    },
    /// A different query or scope: resuming would answer a question the earlier
    /// call never asked.
    DifferentSearch,
}

impl ContinuationError {
    pub fn message(&self) -> String {
        match self {
            ContinuationError::Malformed => {
                "continuationToken is not a token this server issued. Pass back the \
                 continuationToken from a previous partial response, unchanged, or omit it to \
                 start a new scan."
                    .to_string()
            }
            // A content edit to an already-indexed file changes no membership,
            // so `revision` stands still while `applied_batches` moves. Naming
            // only the revision printed "issued at 3, but the index is now at
            // 3" - a correct refusal that read as a server defect.
            ContinuationError::IndexMoved { token, current } => {
                let what = if token.revision == current.revision {
                    "files changed on disk".to_string()
                } else {
                    format!(
                        "the indexed file set changed (revision {} to {})",
                        token.revision, current.revision
                    )
                };
                format!(
                    "continuationToken was issued before {what}, so resuming could skip or repeat \
                     files. Re-run the search without the token."
                )
            }
            ContinuationError::DifferentSearch => {
                "continuationToken does not match this call. The query or scope differs, or the \
                 token was modified after it was issued, or the server restarted. A token belongs \
                 to the run that issued it, because a restart resets the counters it is pinned to. \
                 Pass it back unchanged with the original query, match, case, and scope, or re-run \
                 without it."
                    .to_string()
            }
        }
    }
}

/// Validate a token against this call and return the path to resume at.
pub fn decode(
    token: &str,
    identity: &ScanIdentity,
    stamp: IndexStamp,
) -> Result<(String, String), ContinuationError> {
    // `resume_at` is last and takes the remainder, so a path containing the
    // separator survives the split intact.
    let mut parts = token.splitn(5, ':');
    let (Some(version), Some(revision), Some(digest), Some(content), Some(resume_at)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(ContinuationError::Malformed);
    };

    if version != VERSION
        || resume_at.is_empty()
        || content.len() != 32
        || !content.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ContinuationError::Malformed);
    }
    let mut stamp_parts = revision.split('.');
    let (Some(token_revision), Some(token_batches), Some(token_offered), None) = (
        stamp_parts.next(),
        stamp_parts.next(),
        stamp_parts.next(),
        stamp_parts.next(),
    ) else {
        return Err(ContinuationError::Malformed);
    };
    let (Ok(token_revision), Ok(token_batches), Ok(token_offered), Ok(digest)) = (
        token_revision.parse::<u64>(),
        token_batches.parse::<u64>(),
        token_offered.parse::<u64>(),
        u64::from_str_radix(digest, 16),
    ) else {
        return Err(ContinuationError::Malformed);
    };

    // Checked before the digest so the ordinary case - a token outlived by an
    // index that moved on - gets the message that explains itself, rather than
    // the catch-all below.
    let token_stamp = IndexStamp {
        revision: token_revision,
        applied_batches: token_batches,
        offered: token_offered,
    };
    if token_stamp != stamp {
        return Err(ContinuationError::IndexMoved {
            token: token_stamp,
            current: stamp,
        });
    }
    // Over the stamp and path the token carries, not merely the search: a token
    // whose text was edited fails here instead of resuming somewhere arbitrary.
    if digest != identity.digest(token_stamp, resume_at, content) {
        return Err(ContinuationError::DifferentSearch);
    }

    Ok((resume_at.to_string(), content.to_string()))
}

/// Drop the files an earlier call already searched.
///
/// `files` is sorted, and `resume_at` is the first file the earlier scan did
/// not finish, so the resumed scan starts at it inclusively. A `resume_at` that
/// no longer exists (deleted while the index revision held) partitions the same
/// way, so the resume still covers everything after it.
pub fn remaining<'a>(files: &'a [String], resume_at: &str) -> &'a [String] {
    let start = files.partition_point(|f| f.as_str() < resume_at);
    &files[start..]
}

#[cfg(test)]
mod tests {
    use super::*;
    const CONTENT: &str = "0123456789abcdef0123456789abcdef";
    fn encode(identity: &ScanIdentity, stamp: IndexStamp, path: &str) -> String {
        super::encode(identity, stamp, path, CONTENT)
    }
    fn decode(
        token: &str,
        identity: &ScanIdentity,
        stamp: IndexStamp,
    ) -> Result<String, ContinuationError> {
        super::decode(token, identity, stamp).map(|(path, _)| path)
    }

    #[test]
    fn the_content_fingerprint_is_bound_to_the_token() {
        let token = super::encode(&identity(), stamp(1, 0), "a:b.rs", CONTENT);
        assert_eq!(
            super::decode(&token, &identity(), stamp(1, 0)).ok(),
            Some(("a:b.rs".into(), CONTENT.into()))
        );
        let edited = token.replace(CONTENT, &"0".repeat(32));
        assert!(matches!(
            super::decode(&edited, &identity(), stamp(1, 0)),
            Err(ContinuationError::DifferentSearch)
        ));
    }

    fn stamp(revision: u64, applied_batches: u64) -> IndexStamp {
        IndexStamp {
            revision,
            applied_batches,
            offered: 0,
        }
    }

    /// A stamp whose only difference is a watcher event that has not flushed yet.
    fn stamp_with_offer(revision: u64, applied_batches: u64, offered: u64) -> IndexStamp {
        IndexStamp {
            revision,
            applied_batches,
            offered,
        }
    }

    fn identity() -> ScanIdentity<'static> {
        ScanIdentity {
            session: "pid.1.C:/ws",
            target: "content",
            route: "strictContent",
            query: "rate.?limit",
            match_mode: "regex",
            case: "auto",
            path_prefix: None,
            globs: &[],
            languages: &[],
        }
    }

    #[test]
    fn a_token_round_trips_to_the_path_it_names() {
        let token = encode(&identity(), stamp(7, 0), "Initech/Web/Areas/A.cs");
        assert_eq!(
            decode(&token, &identity(), stamp(7, 0)).ok(),
            Some("Initech/Web/Areas/A.cs".to_string())
        );
    }

    #[test]
    fn a_path_containing_the_separator_survives() {
        let token = encode(&identity(), stamp(1, 0), "weird:name/file.cs");
        assert_eq!(
            decode(&token, &identity(), stamp(1, 0)).ok(),
            Some("weird:name/file.cs".to_string())
        );
    }

    /// The workspace moving under a token is the case that would silently skip
    /// or repeat files, so it must be refused rather than served.
    #[test]
    fn a_token_from_another_index_revision_is_refused() {
        let token = encode(&identity(), stamp(7, 0), "a.cs");
        let err = decode(&token, &identity(), stamp(8, 0)).expect_err("refused");
        assert!(matches!(err, ContinuationError::IndexMoved { .. }));
        assert!(
            err.message().contains("revision 7 to 8"),
            "{}",
            err.message()
        );
    }

    /// A content edit changes no membership, so `revision` does not move - but
    /// the strict scans read from disk and would see it. Keying on `revision`
    /// alone let a token survive an edit and skip the edited prefix.
    #[test]
    fn a_token_is_refused_after_an_edit_that_changed_no_membership() {
        let token = encode(&identity(), stamp(3, 11), "a.cs");
        assert!(decode(&token, &identity(), stamp(3, 11)).is_ok());

        let err = decode(&token, &identity(), stamp(3, 12)).expect_err("refused");
        assert!(
            matches!(err, ContinuationError::IndexMoved { .. }),
            "an applied batch must invalidate the token even at the same revision"
        );
    }

    /// The gate's counters restart at zero, so the stamp alone cannot tell a
    /// fresh server from the one that issued the token.
    ///
    /// A token made at stamp 0.0 before a restart validated cleanly against a
    /// newly started server also at 0.0 - and against a different workspace at
    /// those counters - after which the resume partitioned a scope the token
    /// never described.
    #[test]
    fn a_token_from_another_server_run_or_workspace_is_refused() {
        let token = encode(&identity(), stamp(0, 0), "a.cs");

        let after_restart = ScanIdentity {
            session: "pid.2.C:/ws",
            ..identity()
        };
        assert!(
            matches!(
                decode(&token, &after_restart, stamp(0, 0)),
                Err(ContinuationError::DifferentSearch)
            ),
            "a restarted server must not honour the previous run's token"
        );

        let other_workspace = ScanIdentity {
            session: "pid.1.C:/other",
            ..identity()
        };
        assert!(matches!(
            decode(&token, &other_workspace, stamp(0, 0)),
            Err(ContinuationError::DifferentSearch)
        ));
    }

    /// A content edit moves `applied_batches` and leaves `revision` alone, so
    /// naming only the revision produced "issued at 3, but the index is now at
    /// 3" - a correct refusal that read as a server defect.
    #[test]
    fn a_refusal_after_a_content_edit_does_not_claim_the_revision_changed() {
        let token = encode(&identity(), stamp(3, 11), "a.cs");
        let message = decode(&token, &identity(), stamp(3, 12))
            .expect_err("refused")
            .message();
        assert!(
            message.contains("files changed on disk"),
            "names what actually changed: {message}"
        );
        assert!(
            !message.contains("3 to 3"),
            "and never reports a revision as different from itself: {message}"
        );
    }

    /// A watcher event that has not flushed yet still invalidates the token.
    ///
    /// `applied_batches` only moves once the debounce window closes, so between an
    /// edit and its apply the index looks untouched. A token watching applies alone
    /// was content for that whole window - long enough for a resumed scan to finish
    /// and report exhaustive over a file the pending edit had already changed.
    #[test]
    fn a_queued_watcher_event_invalidates_the_token() {
        let token = encode(&identity(), stamp_with_offer(3, 11, 40), "a.cs");
        assert!(decode(&token, &identity(), stamp_with_offer(3, 11, 40)).is_ok());

        let err = decode(&token, &identity(), stamp_with_offer(3, 11, 41)).expect_err("refused");
        assert!(
            matches!(err, ContinuationError::IndexMoved { .. }),
            "an event queued but not yet applied must still invalidate the token"
        );
    }

    /// `target: auto` hashes the same before and after the semantic tier comes
    /// up, so without the resolved route a token issued by an exhaustive scan
    /// would be accepted by a semantic route that ignores the scope entirely.
    #[test]
    fn a_token_from_a_different_route_is_refused() {
        let token = encode(&identity(), stamp(1, 0), "a.cs");
        let other_route = ScanIdentity {
            route: "semantic",
            ..identity()
        };
        assert!(matches!(
            decode(&token, &other_route, stamp(1, 0)),
            Err(ContinuationError::DifferentSearch)
        ));
    }

    #[test]
    fn a_token_from_a_different_search_is_refused() {
        let token = encode(&identity(), stamp(3, 0), "a.cs");

        let other_query = ScanIdentity {
            query: "something-else",
            ..identity()
        };
        assert!(matches!(
            decode(&token, &other_query, stamp(3, 0)),
            Err(ContinuationError::DifferentSearch)
        ));

        let other_scope = ScanIdentity {
            path_prefix: Some("Initech/"),
            ..identity()
        };
        assert!(matches!(
            decode(&token, &other_scope, stamp(3, 0)),
            Err(ContinuationError::DifferentSearch)
        ));

        let globs = vec!["**/*.cs".to_string()];
        let other_globs = ScanIdentity {
            globs: &globs,
            ..identity()
        };
        assert!(matches!(
            decode(&token, &other_globs, stamp(3, 0)),
            Err(ContinuationError::DifferentSearch)
        ));

        let other_mode = ScanIdentity {
            match_mode: "literal",
            ..identity()
        };
        assert!(matches!(
            decode(&token, &other_mode, stamp(3, 0)),
            Err(ContinuationError::DifferentSearch)
        ));
    }

    /// Everything the token carries must be under the digest.
    ///
    /// The digest once covered only the search, leaving the stamp and the resume
    /// path as plain editable text. Rewriting a stale token's stamp to the
    /// current one got it accepted, and swapping the trailing path made
    /// `remaining` partition at any point the caller chose - skipping or
    /// repeating files instead of refusing.
    #[test]
    fn an_edited_token_is_refused_rather_than_resumed() {
        let token = encode(&identity(), stamp(4, 9), "src/m.rs");

        // The stamp rewritten to whatever the server is at now.
        let restamped = token.replacen("v2:4.9.0:", "v2:5.10.0:", 1);
        assert!(
            matches!(
                decode(&restamped, &identity(), stamp(5, 10)),
                Err(ContinuationError::DifferentSearch)
            ),
            "a token restamped to the current index must not be accepted"
        );

        // The resume path swapped for a later one, to skip the files between.
        let moved = token.replacen(":src/m.rs", ":src/zzz.rs", 1);
        assert!(
            matches!(
                decode(&moved, &identity(), stamp(4, 9)),
                Err(ContinuationError::DifferentSearch)
            ),
            "a token with a substituted resume path must not be accepted"
        );

        // And the untouched token still works.
        assert_eq!(
            decode(&token, &identity(), stamp(4, 9)).ok(),
            Some("src/m.rs".to_string())
        );
    }

    #[test]
    fn garbage_is_refused_without_panicking() {
        for bad in [
            "",
            "nonsense",
            "v9:1:0000000000000000:a.cs",
            "v1:notanumber:0000000000000000:a.cs",
            "v1:1:nothex:a.cs",
            "v1:1:0000000000000000:",
            "v1:1",
        ] {
            assert!(
                matches!(
                    decode(bad, &identity(), stamp(1, 0)),
                    Err(ContinuationError::Malformed)
                ),
                "expected {bad:?} to be rejected as malformed"
            );
        }
    }

    /// The property the whole feature rests on: resuming covers every file the
    /// first scan missed, exactly once.
    #[test]
    fn resuming_covers_the_remainder_exactly_once() {
        let files: Vec<String> = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        // The first scan finished a.rs and b.rs, and named c.rs as the first
        // file nobody finished.
        let scanned_first = &files[..2];
        let rest = remaining(&files, "c.rs");

        assert_eq!(rest, &files[2..]);
        let together: Vec<&String> = scanned_first.iter().chain(rest.iter()).collect();
        assert_eq!(together.len(), files.len(), "no file searched twice");
        assert!(
            files.iter().all(|f| together.contains(&f)),
            "no file skipped"
        );
    }

    #[test]
    fn a_resume_point_that_no_longer_exists_still_covers_what_follows() {
        let files: Vec<String> = ["a.rs", "c.rs", "d.rs"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // c.rs was named, then deleted; the partition point is unchanged.
        assert_eq!(remaining(&files, "b.rs"), &files[1..]);
    }

    #[test]
    fn resuming_past_the_end_yields_nothing_rather_than_wrapping() {
        let files: Vec<String> = ["a.rs", "b.rs"].iter().map(|s| s.to_string()).collect();
        assert!(remaining(&files, "z.rs").is_empty());
    }
}
