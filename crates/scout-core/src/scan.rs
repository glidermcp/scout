//! Reading workspace source: which files a tier will read, and how a match
//! inside one is previewed.
//!
//! This lives here rather than in a tier crate because the tiers must agree.
//! Invariant 3 promises strict search has `rg`-parity *over the same scope*,
//! and `data.route` promises a query means the same thing whichever tier
//! answers it — both break quietly if the lexical tier and the structural tier
//! hold different opinions about which files are readable text, or hand back
//! previews with differently-shaped `matchSpans`. One definition, one behavior.

/// Files larger than this are skipped rather than read whole into memory — a
/// single unignored minified bundle or log must not OOM the server or blow the
/// whole time budget. A skipped file voids the completeness promise, so callers
/// report `partial` rather than pretending the scan was exhaustive.
pub const MAX_SCAN_FILE_BYTES: u64 = 24 * 1024 * 1024;

/// Why an exhaustive scan stopped before reaching the end of its scope.
///
/// Each limit has a different remedy, so the reason has to travel with the stop
/// rather than being inferred at the reporting layer: telling someone to raise the
/// time budget when the scan actually hit the parse cap sends them to a setting
/// that cannot make the scan complete.
/// A match cap used to be a third reason. It bounded how many matches one
/// request would count, which made `total` a floor and left a caller unable to
/// say how many matches a repository actually holds — ripgrep answers that, and
/// a search that cannot is not comparable with one that can. Counting is cheap
/// next to reading the file, so the scan now always counts to the end of what
/// it read, and only the clock and the parse cap stop it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The wall-clock budget (`limits.find-budget-ms`) expired.
    Budget,
    /// The structural parse cap (`limits.structural-parse-cap`) was reached.
    ParseCap,
}

/// Where and why a scan stopped early. One value so the two can never drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanStop {
    /// The workspace-relative path the scan reached before stopping.
    pub at: String,
    pub reason: StopReason,
}

impl ScanStop {
    pub fn new(at: &str, reason: StopReason) -> ScanStop {
        ScanStop {
            at: at.to_string(),
            reason,
        }
    }
}

/// How much of a file decides whether it is binary (ripgrep's window).
pub const BINARY_SNIFF_BYTES: usize = 8192;

/// Looks binary: a NUL byte in the first 8 KiB (ripgrep's heuristic — matching
/// it is what keeps strict search at parity with `rg` over the same scope).
///
/// Call [`utf16_bom`] first. UTF-16 text holds a NUL byte in most characters.
/// This rule therefore calls every UTF-16 file binary. `rg` decodes a marked
/// file first, and applies the same rule to the text.
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_SNIFF_BYTES).any(|&b| b == 0)
}

/// The byte order of a UTF-16 file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Utf16Endian {
    Little,
    Big,
}

/// Reads a UTF-16 byte-order mark from the start of a file.
///
/// A UTF-32LE file also starts with `FF FE`. Its next two bytes are NUL, and
/// this function uses them to reject it. Scout has no UTF-32 decoder. A UTF-32
/// file decoded as UTF-16 gives NUL characters, and they match nothing.
pub fn utf16_bom(bytes: &[u8]) -> Option<Utf16Endian> {
    match bytes {
        [0xFF, 0xFE, 0x00, 0x00, ..] => None,
        [0xFF, 0xFE, ..] => Some(Utf16Endian::Little),
        [0xFE, 0xFF, ..] => Some(Utf16Endian::Big),
        _ => None,
    }
}

/// Decodes UTF-16 to UTF-8. `body` excludes the byte-order mark.
///
/// The decode is lossy on purpose. An unpaired surrogate becomes U+FFFD, and
/// the read continues. A strict decode would fail, and the file would leave the
/// scope again. The function drops a trailing odd byte for the same reason.
fn decode_utf16(body: &[u8], endian: Utf16Endian) -> String {
    let units: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| match endian {
            Utf16Endian::Little => u16::from_le_bytes(pair),
            Utf16Endian::Big => u16::from_be_bytes(pair),
        })
        .collect();
    let mut text = String::from_utf16_lossy(&units);
    // An odd final byte is half of a code unit. `rg` gives it a replacement
    // character, and dropping it instead would let `needle$` match here and not
    // there. The last line of a truncated file is where a search most often
    // looks, so the two tools must agree on what it holds.
    if body.len() % 2 == 1 {
        text.push(char::REPLACEMENT_CHARACTER);
    }
    text
}

/// What a scanning tier got when it tried to read a candidate file.
pub enum ScanRead {
    /// Readable text, in full.
    Text(Vec<u8>),
    /// Binary by the 8 KiB rule; skipped, and not a completeness failure — `rg`
    /// skips it too, so the scope is unchanged.
    Binary,
    /// Over [`MAX_SCAN_FILE_BYTES`]; skipped, which *does* void completeness.
    TooLarge,
}

/// Read a candidate file for scanning.
///
/// Binaries are rejected after the 8 KiB sniff instead of being read whole and
/// thrown away — a workspace that vendors its dependencies (a `Packages/` tree of
/// NuGet `.dll`s, `node_modules`, build output) otherwise spends most of the scan
/// budget pulling megabytes into memory only to discard them. The size check reads
/// metadata from the open handle rather than the path, so a scanned file costs one
/// path resolution rather than two.
///
/// Shared by every tier for the reason at the top of this module: they must agree
/// on which files are readable text, or `rg`-parity over "the same scope" is not a
/// meaningful claim.
pub fn read_scannable(path: &std::path::Path) -> std::io::Result<ScanRead> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?;
    if file.metadata().map(|m| m.len()).unwrap_or(0) > MAX_SCAN_FILE_BYTES {
        return Ok(ScanRead::TooLarge);
    }

    // Fill the sniff window exactly: a short read is not EOF, and stopping early
    // would sniff less than `looks_binary` inspects.
    let mut bytes = vec![0u8; BINARY_SNIFF_BYTES];
    let mut filled = 0;
    while filled < bytes.len() {
        match file.read(&mut bytes[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    bytes.truncate(filled);

    // Decode before the binary rule. UTF-16 text holds a NUL byte in most
    // characters, so that rule rejects every UTF-16 file. The scan then reported
    // `exhaustive: true` over content it never read. PowerShell writes UTF-16 by
    // default, so a tracked script answered "not found" for text it contains.
    if let Some(endian) = utf16_bom(&bytes) {
        // Only a file that filled the window can have more to read.
        if filled == BINARY_SNIFF_BYTES {
            file.read_to_end(&mut bytes)?;
        }
        let decoded = decode_utf16(&bytes[2..], endian).into_bytes();

        // The decode grows some files. UTF-16 holds a CJK character in 2 bytes,
        // and UTF-8 holds it in 3. The size rule therefore runs again on the
        // decoded bytes. `indexable_text` applies the same limit to the same
        // buffer, so a file that passes here and fails there would reach the
        // text tiers and leave the semantic tier without it.
        if decoded.len() as u64 > MAX_SCAN_FILE_BYTES {
            return Ok(ScanRead::TooLarge);
        }
        // The mark says UTF-16. It does not say text. A NUL character in the
        // decoded text means binary under the rule `rg` applies, so the rule
        // runs again on the result of the decode.
        //
        // The whole buffer is checked, not the first window. The window exists
        // to keep a binary file from being read whole, and this file is already
        // in memory, so the reason for the limit is gone. `rg` stops at a NUL
        // wherever it appears, and a NUL past 8 KiB is common in a decoded blob.
        if decoded.contains(&0) {
            return Ok(ScanRead::Binary);
        }
        return Ok(ScanRead::Text(decoded));
    }

    if looks_binary(&bytes) {
        return Ok(ScanRead::Binary);
    }
    // Only a file that filled the window can have more to read.
    if filled == BINARY_SNIFF_BYTES {
        file.read_to_end(&mut bytes)?;
    }
    Ok(ScanRead::Text(bytes))
}

/// Digests of the exact inputs a scan reads, in scope order.
/// The list costs 16 bytes per file and contains no source text.
#[derive(Debug, Default, Clone)]
pub struct ScanFingerprint(Vec<[u8; 16]>);

impl ScanFingerprint {
    pub fn digests(&self) -> &[[u8; 16]] {
        &self.0
    }
    pub fn from_digests(digests: Vec<[u8; 16]>) -> Self {
        Self(digests)
    }
    pub fn push(&mut self, digest: [u8; 16]) {
        self.0.push(digest);
    }

    pub fn extend(&mut self, other: &Self) {
        self.0.extend_from_slice(&other.0);
    }

    pub fn finish(&self) -> String {
        use xxhash_rust::xxh3::Xxh3;
        let mut hash = Xxh3::new();
        for digest in &self.0 {
            hash.update(digest);
        }
        format!("{:032x}", hash.digest128())
    }
}

/// Hash the path and the buffer that the matcher consumes, before any prefilter.
/// Binary and unreadable states have distinct markers. Neither stores file content.
pub fn file_fingerprint(path: &str, read: &std::io::Result<ScanRead>) -> [u8; 16] {
    use xxhash_rust::xxh3::Xxh3;
    let mut hash = Xxh3::new();
    hash.update(&(path.len() as u64).to_le_bytes());
    hash.update(path.as_bytes());
    match read {
        Ok(ScanRead::Text(bytes)) => {
            hash.update(&[0]);
            hash.update(bytes);
        }
        Ok(ScanRead::Binary) => {
            hash.update(&[1]);
        }
        Ok(ScanRead::TooLarge) => {
            hash.update(&[2]);
        }
        Err(_) => {
            hash.update(&[3]);
        }
    }
    hash.digest128().to_le_bytes()
}

/// Path scans consume index strings, so their identities do not need disk reads.
pub fn path_fingerprint(path: &str) -> [u8; 16] {
    xxhash_rust::xxh3::xxh3_128(path.as_bytes()).to_le_bytes()
}

/// Window `line` to at most `max_chars` around `anchor` — the match being
/// reported, not the first match on the line, so a later match on a long line
/// is not previewed around a hit it does not contain. Elides with `…` on each
/// trimmed side and remaps `spans_chars` (character offsets into `line`) to
/// offsets into the returned preview, dropping any that fall outside the
/// window. Never returns whole files: that is the `find` output contract.
pub fn build_preview(
    line: &str,
    spans_chars: &[(usize, usize)],
    anchor: (usize, usize),
    max_chars: usize,
) -> (String, Vec<(usize, usize)>) {
    let line_chars: Vec<char> = line.chars().collect();
    if line_chars.len() <= max_chars {
        return (line.to_string(), spans_chars.to_vec());
    }
    let lead = max_chars / 4;
    let start = anchor
        .0
        .saturating_sub(lead)
        .min(line_chars.len().saturating_sub(max_chars));
    let end = (start + max_chars).min(line_chars.len());
    let mut preview = String::new();
    if start > 0 {
        preview.push('…');
    }
    preview.extend(&line_chars[start..end]);
    if end < line_chars.len() {
        preview.push('…');
    }
    let offset_shift = usize::from(start > 0); // the leading ellipsis char
    let remapped = spans_chars
        .iter()
        .filter(|(s, e)| *s >= start && *e <= end)
        .map(|(s, e)| (s - start + offset_shift, e - start + offset_shift))
        .collect();
    (preview, remapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_cover_paths_content_and_read_state() {
        let text = Ok(ScanRead::Text(b"needle".to_vec()));
        let original = file_fingerprint("a.rs", &text);
        assert_ne!(original, file_fingerprint("b.rs", &text));
        assert_ne!(
            original,
            file_fingerprint("a.rs", &Ok(ScanRead::Text(b"absent".to_vec())))
        );
        assert_ne!(
            file_fingerprint("a.rs", &Ok(ScanRead::Binary)),
            file_fingerprint("a.rs", &Ok(ScanRead::TooLarge))
        );
        let mut prefix = ScanFingerprint::default();
        prefix.push(original);
        let mut suffix = ScanFingerprint::default();
        suffix.push(file_fingerprint("b.rs", &text));
        prefix.extend(&suffix);
        let mut whole = ScanFingerprint::default();
        whole.push(original);
        whole.push(file_fingerprint("b.rs", &text));
        assert_eq!(prefix.finish(), whole.finish());
    }

    #[test]
    fn preview_windows_around_the_anchor_and_remaps_spans() {
        let line = "a".repeat(100);
        // Short enough: returned whole, spans untouched.
        let (p, s) = build_preview(&line, &[(3, 5)], (3, 5), 200);
        assert_eq!(p, line);
        assert_eq!(s, vec![(3, 5)]);

        // Anchored mid-line: the window follows the match, both sides elide,
        // and the span is remapped past the leading ellipsis.
        let (p, s) = build_preview(&line, &[(50, 52)], (50, 52), 20);
        assert_eq!(p.chars().count(), 22, "20 chars plus an ellipsis each side");
        assert!(p.starts_with('…') && p.ends_with('…'));
        let (bs, be) = s[0];
        assert_eq!(
            p.chars().skip(bs).take(be - bs).collect::<String>(),
            "aa",
            "the remapped span still covers the match inside the preview"
        );

        // Anchored near the end: the window clamps to the line rather than
        // running past it, so there is nothing to elide on the right.
        let (p, _) = build_preview(&line, &[(90, 92)], (90, 92), 20);
        assert_eq!(p.chars().count(), 21, "20 chars plus one leading ellipsis");
        assert!(p.starts_with('…') && !p.ends_with('…'));
    }

    #[test]
    fn read_scannable_classifies_text_binary_and_oversized() {
        let dir = tempfile::tempdir().unwrap();

        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        assert!(matches!(
            read_scannable(&dir.path().join("a.txt")).unwrap(),
            ScanRead::Text(b) if b == b"needle\n"
        ));

        std::fs::write(dir.path().join("blob.bin"), b"needle\x00needle").unwrap();
        assert!(matches!(
            read_scannable(&dir.path().join("blob.bin")).unwrap(),
            ScanRead::Binary
        ));

        std::fs::write(
            dir.path().join("huge.txt"),
            "a".repeat((MAX_SCAN_FILE_BYTES + 1024) as usize),
        )
        .unwrap();
        assert!(matches!(
            read_scannable(&dir.path().join("huge.txt")).unwrap(),
            ScanRead::TooLarge
        ));

        assert!(read_scannable(&dir.path().join("missing.txt")).is_err());
    }

    #[test]
    fn read_scannable_reads_past_the_sniff_window_for_text() {
        // A file longer than the sniff window must come back whole — the early
        // return for binaries must not truncate text at 8 KiB.
        let dir = tempfile::tempdir().unwrap();
        let mut content = "a".repeat(BINARY_SNIFF_BYTES * 3);
        content.push_str("needle");
        std::fs::write(dir.path().join("long.txt"), &content).unwrap();

        let ScanRead::Text(bytes) = read_scannable(&dir.path().join("long.txt")).unwrap() else {
            panic!("expected text");
        };
        assert_eq!(bytes.len(), content.len());
        assert!(bytes.ends_with(b"needle"));
    }

    fn utf16_bytes(text: &str, endian: Utf16Endian) -> Vec<u8> {
        let mut out = match endian {
            Utf16Endian::Little => vec![0xFF, 0xFE],
            Utf16Endian::Big => vec![0xFE, 0xFF],
        };
        for unit in text.encode_utf16() {
            match endian {
                Utf16Endian::Little => out.extend_from_slice(&unit.to_le_bytes()),
                Utf16Endian::Big => out.extend_from_slice(&unit.to_be_bytes()),
            }
        }
        out
    }

    #[test]
    fn read_scannable_decodes_utf16_instead_of_calling_it_binary() {
        // UTF-16 is half NUL bytes, so the binary rule rejected every one of
        // these files. The scan then reported a complete pass over content it
        // never read, which is the one outcome the coverage contract forbids.
        let dir = tempfile::tempdir().unwrap();
        for (name, endian) in [
            ("le.ps1", Utf16Endian::Little),
            ("be.ps1", Utf16Endian::Big),
        ] {
            let path = dir.path().join(name);
            std::fs::write(
                &path,
                utf16_bytes(
                    "$connection.Dispose();
",
                    endian,
                ),
            )
            .unwrap();

            let ScanRead::Text(bytes) = read_scannable(&path).unwrap() else {
                panic!("{name} must read as text");
            };
            assert_eq!(
                String::from_utf8(bytes).unwrap(),
                "$connection.Dispose();
",
                "{name} decodes to the text it holds"
            );
        }
    }

    #[test]
    fn read_scannable_decodes_a_utf16_file_past_the_sniff_window() {
        // The window is filled before the mark is read, so a long file has to
        // pull its remainder before it decodes. Decoding only the window would
        // truncate the file to 8 KiB and lose every match after it.
        let dir = tempfile::tempdir().unwrap();
        let text = format!(
            "{}needle
",
            "a".repeat(BINARY_SNIFF_BYTES)
        );
        let path = dir.path().join("long.ps1");
        std::fs::write(&path, utf16_bytes(&text, Utf16Endian::Little)).unwrap();

        let ScanRead::Text(bytes) = read_scannable(&path).unwrap() else {
            panic!("expected text");
        };
        assert_eq!(String::from_utf8(bytes).unwrap(), text);
    }

    #[test]
    fn read_scannable_keeps_utf16_binary_content_binary() {
        // The mark says UTF-16. It does not say text. A NUL character in the
        // decoded text is the same signal `rg` stops on, so the binary rule
        // runs again on the decode.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blob.ps1");
        let text = format!("head{}tail", char::from(0u8));
        std::fs::write(&path, utf16_bytes(&text, Utf16Endian::Little)).unwrap();

        assert!(
            matches!(read_scannable(&path).unwrap(), ScanRead::Binary),
            "a NUL character survives the decode and still means binary"
        );
    }

    #[test]
    fn read_scannable_rejects_utf16_that_grows_past_the_size_limit() {
        // 2 bytes per character on disk, 3 after the decode. A file under the
        // limit can therefore pass it and then exceed it. `indexable_text`
        // checks the same limit against the decoded buffer, so without this
        // the text tiers would search a file the semantic tier drops.
        let dir = tempfile::tempdir().unwrap();
        let chars = (MAX_SCAN_FILE_BYTES as usize / 2) - 1024;
        let path = dir.path().join("big.txt");
        let cjk = char::from_u32(0x4E00).unwrap().to_string().repeat(chars);
        std::fs::write(&path, utf16_bytes(&cjk, Utf16Endian::Little)).unwrap();

        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert!(
            on_disk <= MAX_SCAN_FILE_BYTES,
            "the raw file is inside the limit"
        );
        assert!(
            matches!(read_scannable(&path).unwrap(), ScanRead::TooLarge),
            "the decoded text is over the limit, and every tier must agree"
        );
    }

    #[test]
    fn read_scannable_finds_a_nul_past_the_window_in_decoded_utf16() {
        // The window rule exists so a binary file is not read whole. A decoded
        // UTF-16 file is already in memory, so the whole buffer is checked.
        // `rg` stops at a NUL wherever it sits, and a blob keeps its NUL bytes
        // well past 8 KiB.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late-nul.ps1");
        let text = format!("{}{}tail", "a".repeat(9000), char::from(0u8));
        std::fs::write(&path, utf16_bytes(&text, Utf16Endian::Little)).unwrap();

        assert!(
            matches!(read_scannable(&path).unwrap(), ScanRead::Binary),
            "a NUL at decoded offset 9000 still means binary"
        );
    }

    #[test]
    fn read_scannable_marks_an_odd_utf16_tail_with_a_replacement_character() {
        // Half a code unit is not nothing. `rg` gives it U+FFFD, so dropping it
        // would let a `needle$` search match here and not there.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("odd.ps1");
        let mut raw = utf16_bytes("needle", Utf16Endian::Little);
        raw.push(0x21);
        std::fs::write(&path, raw).unwrap();

        let ScanRead::Text(bytes) = read_scannable(&path).unwrap() else {
            panic!("expected text");
        };
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("needle{}", char::REPLACEMENT_CHARACTER),
            "the incomplete unit is kept as a replacement character"
        );
    }

    #[test]
    fn read_scannable_leaves_utf32_binary() {
        // A UTF-32LE file starts with FF FE too. Scout has no UTF-32 decoder.
        // A UTF-32 file decoded as UTF-16 gives NUL characters. They match
        // nothing, so the file stays binary.
        let dir = tempfile::tempdir().unwrap();
        let mut content = vec![0xFF, 0xFE, 0x00, 0x00];
        content.extend_from_slice(&[0x61, 0x00, 0x00, 0x00]);
        let path = dir.path().join("utf32.bin");
        std::fs::write(&path, &content).unwrap();

        assert!(
            matches!(read_scannable(&path).unwrap(), ScanRead::Binary),
            "a UTF-32 mark is not a UTF-16 mark"
        );
        assert_eq!(utf16_bom(&content), None);
    }

    #[test]
    fn read_scannable_only_sniffs_the_first_window() {
        // rg's rule: a NUL past the first 8 KiB does not make a file binary, and
        // reading in two steps must not change that.
        let dir = tempfile::tempdir().unwrap();
        let mut content = vec![b'a'; BINARY_SNIFF_BYTES];
        content.push(0);
        content.extend_from_slice(b"needle");
        std::fs::write(dir.path().join("late-nul.txt"), &content).unwrap();

        let ScanRead::Text(bytes) = read_scannable(&dir.path().join("late-nul.txt")).unwrap()
        else {
            panic!("a late NUL is not binary");
        };
        assert_eq!(bytes, content);
    }

    #[test]
    fn binary_detection_follows_ripgreps_rule() {
        assert!(looks_binary(b"fn a() {}\x00"));
        assert!(!looks_binary(b"fn a() {}"));
        assert!(!looks_binary("héllo wörld ✨".as_bytes()), "utf-8 is text");
        // Past the sniffed window: rg reads only the first 8 KiB, so a NUL
        // beyond it does not make the file binary.
        let mut late = vec![b'a'; 8192];
        late.push(0);
        assert!(!looks_binary(&late));
    }
}
